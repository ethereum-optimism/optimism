//! Build metadata injected by the release build (`GIT_VERSION`, `GIT_COMMIT`).

op_version::version_accessors!(pub);

/// The release version (no leading `v`), e.g. `1.2.3`, or `0.0.0-dev` for an unreleased build.
pub fn version() -> &'static str {
    BUILD_INFO.version()
}

/// The first 8 characters of the build's commit SHA, or `unknown` for an unreleased build.
pub fn short_sha() -> &'static str {
    BUILD_INFO.short_sha()
}
