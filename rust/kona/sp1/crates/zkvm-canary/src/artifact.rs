//! Published super-range artifact loading and identity derivation.

use std::{future::Future, io::Read, sync::Arc, time::Duration};

use alloy_primitives::B256;
use anyhow::{Context, Result, anyhow, bail, ensure};
use sha2::{Digest, Sha256};
use sp1_sdk::{Elf, HashableKey, LightProver, Prover, ProvingKey};
use url::Url;

/// Immutable identity of the SP1 program used by an attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArtifactIdentity {
    /// Derived verification-key hash of the super-range ELF.
    pub range_vkey: B256,
    /// SHA-256 digest of the decompressed super-range ELF.
    pub elf_sha256: B256,
}

/// Suffix of the published super-range ELF, from the CI job `kona-sp1-publish-prestate-artifacts`.
pub(crate) const RANGE_ARTIFACT_SUFFIX: &str = ".range.bin.gz";
/// Suffix of the published log-commitment ELF; see [`RANGE_ARTIFACT_SUFFIX`].
const LOG_COMMITMENT_ARTIFACT_SUFFIX: &str = ".log.bin.gz";

/// Location and deadline for loading the published super-range ELFs.
#[derive(Clone, Debug)]
pub struct ArtifactConfig {
    /// Direct URL of the gzip-compressed range ELF.
    pub url: Url,
    /// Direct URL of the gzip-compressed log-commitment ELF published beside `url`.
    log_commitment_url: Url,
    /// Whole-request deadline.
    pub fetch_timeout: Duration,
    /// Whether diagnostic `file://` loading is allowed.
    pub allow_file: bool,
}

impl ArtifactConfig {
    /// The config of the range ELF at `url` and the log-commitment ELF beside it, or `None` when
    /// `url` does not name a `.range.bin.gz` file.
    pub fn new(url: Url, fetch_timeout: Duration, allow_file: bool) -> Option<Self> {
        let base = url.path().strip_suffix(RANGE_ARTIFACT_SUFFIX)?;
        let mut log_commitment_url = url.clone();
        log_commitment_url.set_path(&format!("{base}{LOG_COMMITMENT_ARTIFACT_SUFFIX}"));
        Some(Self { url, log_commitment_url, fetch_timeout, allow_file })
    }
}

/// Decompressed range ELF bytes with a successfully derived SP1 identity, and the
/// log-commitment ELF published with them.
#[derive(Clone)]
pub struct ValidatedRangeArtifact {
    bytes: Arc<[u8]>,
    identity: ArtifactIdentity,
    log_commitment_bytes: Arc<[u8]>,
    log_commitment_sha256: B256,
}

impl std::fmt::Debug for ValidatedRangeArtifact {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ValidatedRangeArtifact")
            .field("identity", &self.identity)
            .field("byte_len", &self.bytes.len())
            .field("log_commitment_sha256", &self.log_commitment_sha256)
            .field("log_commitment_byte_len", &self.log_commitment_bytes.len())
            .finish()
    }
}

impl ValidatedRangeArtifact {
    /// Returns the loaded program bytes.
    pub fn bytes(&self) -> Arc<[u8]> {
        self.bytes.clone()
    }

    /// Returns the derived artifact identity.
    pub const fn identity(&self) -> ArtifactIdentity {
        self.identity
    }

    /// Returns the loaded log-commitment program bytes.
    pub fn log_commitment_bytes(&self) -> Arc<[u8]> {
        self.log_commitment_bytes.clone()
    }

    /// Returns the SHA-256 digest of the decompressed log-commitment ELF.
    pub const fn log_commitment_sha256(&self) -> B256 {
        self.log_commitment_sha256
    }
}

/// Loads the configured range artifact and derives its identity.
pub async fn load_range_artifact(config: &ArtifactConfig) -> Result<ValidatedRangeArtifact> {
    load_range_artifact_with(config, None, derive_range_vkey).await
}

/// Refetches the configured artifact without repeating SP1 setup for unchanged bytes. The
/// log-commitment ELF is refetched only with changed range bytes: CI uploads it before the range
/// ELF, so a new range ELF finds its own log-commitment ELF beside it unless two publishes overlap.
pub async fn refresh_range_artifact(
    config: &ArtifactConfig,
    current: &ValidatedRangeArtifact,
) -> Result<ValidatedRangeArtifact> {
    load_range_artifact_with(config, Some(current), derive_range_vkey).await
}

async fn load_range_artifact_with<F, Fut>(
    config: &ArtifactConfig,
    current: Option<&ValidatedRangeArtifact>,
    derive_vkey: F,
) -> Result<ValidatedRangeArtifact>
where
    F: FnOnce(Arc<[u8]>) -> Fut,
    Fut: Future<Output = Result<B256>>,
{
    ensure!(!config.fetch_timeout.is_zero(), "artifact fetch timeout must be non-zero");
    let bytes = fetch_elf(&config.url, config).await?;
    let elf_sha256 = sha256(&bytes);
    if let Some(current) = current &&
        current.identity.elf_sha256 == elf_sha256
    {
        return Ok(current.clone());
    }
    let log_commitment_bytes = fetch_elf(&config.log_commitment_url, config).await?;
    let log_commitment_sha256 = sha256(&log_commitment_bytes);
    let identity = ArtifactIdentity { range_vkey: derive_vkey(bytes.clone()).await?, elf_sha256 };
    Ok(ValidatedRangeArtifact { bytes, identity, log_commitment_bytes, log_commitment_sha256 })
}

/// Fetches and decompresses the ELF at `url`.
async fn fetch_elf(url: &Url, config: &ArtifactConfig) -> Result<Arc<[u8]>> {
    validate_artifact_url(url, config.allow_file)?;
    let compressed = fetch(url, config.fetch_timeout, config.allow_file).await?;
    let bytes =
        decompress(&compressed).with_context(|| format!("failed to decode artifact from {url}"))?;
    Ok(bytes.into())
}

fn sha256(bytes: &[u8]) -> B256 {
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    B256::from(digest)
}

async fn derive_range_vkey(bytes: Arc<[u8]>) -> Result<B256> {
    let prover = LightProver::new().await;
    let key = prover
        .setup(Elf::Dynamic(bytes))
        .await
        .context("range ELF setup failed while deriving vkey")?;
    Ok(B256::from(key.verifying_key().bytes32_raw()))
}

fn validate_artifact_url(url: &Url, allow_file: bool) -> Result<()> {
    match url.scheme() {
        "https" => {
            ensure!(
                url.username().is_empty() && url.password().is_none(),
                "artifact URL must not contain credentials"
            );
            ensure!(url.query().is_none(), "artifact URL must not contain a query");
        }
        "file" if allow_file => {}
        "file" => bail!("file artifact URLs are allowed only with --once"),
        scheme => bail!("unsupported artifact URL scheme {scheme}; expected https"),
    }
    Ok(())
}

async fn fetch(url: &Url, timeout: Duration, allow_file: bool) -> Result<Vec<u8>> {
    match url.scheme() {
        "file" if allow_file => {
            let path =
                url.to_file_path().map_err(|()| anyhow!("invalid file artifact URL {url}"))?;
            tokio::fs::read(&path)
                .await
                .with_context(|| format!("failed to read artifact at {url}"))
        }
        "https" => {
            let client = reqwest::Client::builder()
                .timeout(timeout)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .context("failed to build artifact HTTP client")?;
            client
                .get(url.clone())
                .send()
                .await
                .with_context(|| format!("failed to fetch artifact from {url}"))?
                .error_for_status()
                .with_context(|| format!("artifact fetch failed for {url}"))?
                .bytes()
                .await
                .with_context(|| format!("failed to read artifact body from {url}"))
                .map(|bytes| bytes.to_vec())
        }
        _ => bail!("unsupported artifact source {url}"),
    }
}

fn decompress(compressed: &[u8]) -> Result<Vec<u8>> {
    let mut decoder = flate2::read::GzDecoder::new(compressed);
    let mut bytes = Vec::new();
    decoder.read_to_end(&mut bytes).context("artifact is not valid gzip")?;
    ensure!(!bytes.is_empty(), "decompressed artifact is empty");
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use sha2::Sha256;
    use tempfile::TempDir;

    struct Fixture {
        _directory: TempDir,
        config: ArtifactConfig,
        range_bytes: Vec<u8>,
        log_commitment_bytes: Vec<u8>,
    }

    fn fixture() -> Fixture {
        let directory = tempfile::tempdir().unwrap();
        let url = Url::from_file_path(directory.path().join("artifact.range.bin.gz")).unwrap();
        let config = ArtifactConfig::new(url, Duration::from_secs(1), true).unwrap();
        let range_bytes = b"synthetic SP1 ELF identity fixture".to_vec();
        let log_commitment_bytes = b"synthetic log-commitment ELF fixture".to_vec();
        write_gzip(&config.url, &range_bytes);
        write_gzip(&config.log_commitment_url, &log_commitment_bytes);
        Fixture { _directory: directory, config, range_bytes, log_commitment_bytes }
    }

    fn write_gzip(url: &Url, bytes: &[u8]) {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(bytes).unwrap();
        std::fs::write(url.to_file_path().unwrap(), encoder.finish().unwrap()).unwrap();
    }

    #[test]
    fn log_commitment_elf_is_published_beside_the_range_elf() {
        let config =
            |url| ArtifactConfig::new(Url::parse(url).unwrap(), Duration::from_secs(1), false);
        let derived = config("https://h/p/develop.range.bin.gz").unwrap().log_commitment_url;
        assert_eq!(derived.as_str(), "https://h/p/develop.log.bin.gz");
        assert!(config("https://h/p/develop.bin.gz").is_none());
    }

    #[tokio::test]
    async fn load_range_artifact_derives_identity() {
        let fixture = fixture();
        let config = &fixture.config;
        let expected_vkey = B256::repeat_byte(0x22);
        let artifact =
            load_range_artifact_with(config, None, move |_| async move { Ok(expected_vkey) })
                .await
                .unwrap();
        let expected_digest: [u8; 32] = Sha256::digest(&fixture.range_bytes).into();
        assert_eq!(&*artifact.bytes(), fixture.range_bytes);
        assert_eq!(artifact.identity().range_vkey, expected_vkey);
        assert_eq!(artifact.identity().elf_sha256, B256::from(expected_digest));
        let expected_log_digest: [u8; 32] = Sha256::digest(&fixture.log_commitment_bytes).into();
        assert_eq!(&*artifact.log_commitment_bytes(), fixture.log_commitment_bytes);
        assert_eq!(artifact.log_commitment_sha256(), B256::from(expected_log_digest));
    }

    #[tokio::test]
    async fn missing_log_commitment_elf_fails_the_load() {
        let fixture = fixture();
        std::fs::remove_file(fixture.config.log_commitment_url.to_file_path().unwrap()).unwrap();
        let error = load_range_artifact_with(&fixture.config, None, |_| async { Ok(B256::ZERO) })
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("artifact.log.bin.gz"), "{error:#}");
    }

    #[tokio::test]
    async fn load_range_artifact_rejects_invalid_or_empty_gzip() {
        let fixture = fixture();
        let config = &fixture.config;
        std::fs::write(config.url.to_file_path().unwrap(), b"not gzip").unwrap();
        let error =
            load_range_artifact_with(config, None, |_| async { Ok(B256::ZERO) }).await.unwrap_err();
        assert!(format!("{error:#}").contains("valid gzip"));

        write_gzip(&config.url, &[]);
        let error =
            load_range_artifact_with(config, None, |_| async { Ok(B256::ZERO) }).await.unwrap_err();
        assert!(format!("{error:#}").contains("empty"));
    }

    #[tokio::test]
    async fn refresh_skips_vkey_setup_for_unchanged_bytes() {
        let fixture = fixture();
        let config = &fixture.config;
        let current =
            load_range_artifact_with(config, None, |_| async { Ok(B256::repeat_byte(0x22)) })
                .await
                .unwrap();
        write_gzip(&config.log_commitment_url, b"later log-commitment ELF");

        let refreshed = load_range_artifact_with(config, Some(&current), |_| async {
            panic!("unchanged bytes must not repeat SP1 setup")
        })
        .await
        .unwrap();

        assert_eq!(refreshed.identity(), current.identity());
        assert_eq!(&*refreshed.log_commitment_bytes(), fixture.log_commitment_bytes);
    }

    #[tokio::test]
    async fn refresh_loads_changed_bytes_and_derives_a_new_identity() {
        let fixture = fixture();
        let config = &fixture.config;
        let current =
            load_range_artifact_with(config, None, |_| async { Ok(B256::repeat_byte(0x22)) })
                .await
                .unwrap();
        let replacement = b"replacement SP1 ELF";
        let log_commitment_replacement = b"replacement log-commitment ELF";
        write_gzip(&config.url, replacement);
        write_gzip(&config.log_commitment_url, log_commitment_replacement);

        let refreshed = load_range_artifact_with(config, Some(&current), |_| async {
            Ok(B256::repeat_byte(0x44))
        })
        .await
        .unwrap();

        assert_eq!(&*refreshed.bytes(), replacement);
        assert_eq!(refreshed.identity().range_vkey, B256::repeat_byte(0x44));
        assert_ne!(refreshed.identity().elf_sha256, current.identity().elf_sha256);
        assert_eq!(&*refreshed.log_commitment_bytes(), log_commitment_replacement);
    }
}
