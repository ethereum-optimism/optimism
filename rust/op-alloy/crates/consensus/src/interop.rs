//! Commonly used types for interop.

use alloc::string::{String, ToString};
use alloy_eips::eip2930::AccessListItem;
use alloy_primitives::{Address, B256, address};
use core::str::FromStr;
use derive_more::Display;

/// The address of the L2 cross chain inbox predeploy proxy.
pub const CROSS_L2_INBOX_ADDRESS: Address = address!("0x4200000000000000000000000000000000000022");

/// Maximum number of executing-message accesses permitted in one transaction, counting repeated
/// accesses. Matches `op-core/interop/messages.MaxAccessesPerTx`.
pub const MAX_ACCESSES_PER_TX: usize = 64;

/// Maximum number of storage-key entries needed to encode one access, including a chain ID
/// extension. Matches `op-core/interop/messages.MaxEntriesPerAccess`.
pub const MAX_ENTRIES_PER_ACCESS: usize = 3;

/// Parses [`AccessListItem`]s to inbox entries.
///
/// See [`parse_access_list_item_to_inbox_entries`] for more details. Returns a flattened iterator
/// with all inbox entries.
pub fn parse_access_list_items_to_inbox_entries<'a>(
    access_list_items: impl Iterator<Item = &'a AccessListItem>,
) -> impl Iterator<Item = &'a B256> {
    access_list_items.filter_map(parse_access_list_item_to_inbox_entries).flatten()
}

/// Parses an [`AccessListItem`] to inbox entries, if any.
///
/// At most [`MAX_ENTRIES_PER_ACCESS`] inbox entries can exist per access encoded in storage keys
/// targeting [`CROSS_L2_INBOX_ADDRESS`].
///
/// Returns `None` if [`AccessListItem`] address doesn't point to [`CROSS_L2_INBOX_ADDRESS`].
///
/// See: <https://github.com/ethereum-optimism/specs/blob/main/specs/interop/predeploys.md#access-list>
pub fn parse_access_list_item_to_inbox_entries(
    access_list_item: &AccessListItem,
) -> Option<impl Iterator<Item = &B256>> {
    (access_list_item.address == CROSS_L2_INBOX_ADDRESS)
        .then(|| access_list_item.storage_keys.iter())
}

/// The safety level of a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Display)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "kebab-case"))]
pub enum SafetyLevel {
    /// The message is finalized.
    Finalized,
    /// The message is safe across chains.
    #[cfg_attr(feature = "serde", serde(rename = "safe"))]
    CrossSafe,
    /// The message is safe locally.
    LocalSafe,
    /// The message is unsafe across chains.
    CrossUnsafe,
    /// The message is unsafe locally.
    #[cfg_attr(feature = "serde", serde(rename = "unsafe"))]
    LocalUnsafe,
    /// The message is invalid.
    Invalid,
}

impl FromStr for SafetyLevel {
    type Err = SafetyLevelParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "finalized" => Ok(Self::Finalized),
            "safe" => Ok(Self::CrossSafe),
            "local-safe" | "localsafe" => Ok(Self::LocalSafe),
            "cross-unsafe" | "crossunsafe" => Ok(Self::CrossUnsafe),
            "unsafe" => Ok(Self::LocalUnsafe),
            "invalid" => Ok(Self::Invalid),
            _ => Err(SafetyLevelParseError(s.to_string())),
        }
    }
}

/// Error when parsing `SafetyLevel` from string.
#[derive(thiserror::Error, Debug)]
#[error("Invalid SafetyLevel, error: {0}")]
pub struct SafetyLevelParseError(pub String);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(feature = "serde")]
    fn test_safety_level_serde() {
        let level = SafetyLevel::Finalized;
        let json = serde_json::to_string(&level).unwrap();
        assert_eq!(json, r#""finalized""#);

        let level: SafetyLevel = serde_json::from_str(&json).unwrap();
        assert_eq!(level, SafetyLevel::Finalized);
    }

    #[test]
    #[cfg(feature = "serde")]
    fn test_serde_safety_level_fails() {
        let json = r#""failed""#;
        let level: Result<SafetyLevel, _> = serde_json::from_str(json);
        assert!(level.is_err());
    }

    #[test]
    fn test_safety_level_from_str_valid() {
        assert_eq!(SafetyLevel::from_str("finalized").unwrap(), SafetyLevel::Finalized);
        assert_eq!(SafetyLevel::from_str("safe").unwrap(), SafetyLevel::CrossSafe);
        assert_eq!(SafetyLevel::from_str("local-safe").unwrap(), SafetyLevel::LocalSafe);
        assert_eq!(SafetyLevel::from_str("localsafe").unwrap(), SafetyLevel::LocalSafe);
        assert_eq!(SafetyLevel::from_str("cross-unsafe").unwrap(), SafetyLevel::CrossUnsafe);
        assert_eq!(SafetyLevel::from_str("crossunsafe").unwrap(), SafetyLevel::CrossUnsafe);
        assert_eq!(SafetyLevel::from_str("unsafe").unwrap(), SafetyLevel::LocalUnsafe);
        assert_eq!(SafetyLevel::from_str("invalid").unwrap(), SafetyLevel::Invalid);
    }

    #[test]
    fn test_safety_level_from_str_invalid() {
        assert!(SafetyLevel::from_str("unknown").is_err());
        assert!(SafetyLevel::from_str("123").is_err());
        assert!(SafetyLevel::from_str("").is_err());
        assert!(SafetyLevel::from_str("safe ").is_err());
    }

    /// Pins the shared interop access-list limits to match `TestAccessListLimits` in
    /// `op-core/interop/messages/messages_test.go`.
    #[test]
    fn test_access_list_limits() {
        assert_eq!(MAX_ACCESSES_PER_TX, 64);
        assert_eq!(MAX_ENTRIES_PER_ACCESS, 3);
    }
}
