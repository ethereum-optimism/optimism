// Source: https://github.com/ethereum-optimism/optimism/tree/develop/rust/kona
// Copyright © 2023 kona contributors Copyright © 2024 Optimism
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software and
// associated documentation files (the “Software”), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute,
// sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or
// substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED “AS IS”, WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT
// NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
// NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
use crate::interop_filter::CROSS_L2_INBOX_ADDRESS;
use alloy_eips::eip2930::AccessListItem;
use alloy_primitives::B256;

/// Parses [`AccessListItem`]s to inbox entries.
///
/// Return flattened iterator with all inbox entries.
pub fn parse_access_list_items_to_inbox_entries<'a>(
    access_list_items: impl Iterator<Item = &'a AccessListItem>,
) -> impl Iterator<Item = &'a B256> {
    access_list_items.filter_map(parse_access_list_item_to_inbox_entries).flatten()
}

/// Parse [`AccessListItem`] to inbox entries, if any.
/// Max 3 inbox entries can exist per [`AccessListItem`] that points to [`CROSS_L2_INBOX_ADDRESS`].
///
/// Returns `Vec::new()` if [`AccessListItem`] address doesn't point to [`CROSS_L2_INBOX_ADDRESS`].
// Access-list contents follow the interop checkAccessList RPC format.
fn parse_access_list_item_to_inbox_entries(
    access_list_item: &AccessListItem,
) -> Option<impl Iterator<Item = &B256>> {
    (access_list_item.address == CROSS_L2_INBOX_ADDRESS)
        .then(|| access_list_item.storage_keys.iter())
}

/// Type byte of an access-list lookup entry: `[1:4]` zero, `[4:12]` chain ID, `[12:20]` block
/// number, `[20:28]` timestamp, `[28:32]` log index, all big-endian.
const LOOKUP_ENTRY_PREFIX: u8 = 1;

/// Returns the newest initiating-message timestamp among the lookup entries, or `None` if there
/// are none.
pub(crate) fn newest_message_timestamp(inbox_entries: &[B256]) -> Option<u64> {
    inbox_entries
        .iter()
        .filter(|entry| entry[0] == LOOKUP_ENTRY_PREFIX)
        .map(|entry| u64::from_be_bytes(entry[20..28].try_into().expect("8-byte slice")))
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Encodes a lookup entry the way `op-core/interop/messages.Access.lookupEntry` does.
    fn lookup_entry(chain_id: u64, block_number: u64, timestamp: u64, log_index: u32) -> B256 {
        let mut out = B256::ZERO;
        out[0] = LOOKUP_ENTRY_PREFIX;
        out[4..12].copy_from_slice(&chain_id.to_be_bytes());
        out[12..20].copy_from_slice(&block_number.to_be_bytes());
        out[20..28].copy_from_slice(&timestamp.to_be_bytes());
        out[28..32].copy_from_slice(&log_index.to_be_bytes());
        out
    }

    #[test]
    fn newest_message_timestamp_takes_max_lookup_entry() {
        // Checksum (0x03) and chain-ID extension (0x02) entries are skipped even if their
        // timestamp bytes are larger.
        let mut checksum = B256::repeat_byte(0xff);
        checksum[0] = 3;
        let entries = [lookup_entry(10, 5, 1_000, 0), checksum, lookup_entry(10, 7, 1_004, 2)];
        assert_eq!(newest_message_timestamp(&entries), Some(1_004));
    }

    #[test]
    fn newest_message_timestamp_none_without_lookup_entries() {
        assert_eq!(newest_message_timestamp(&[B256::ZERO]), None);
        assert_eq!(newest_message_timestamp(&[]), None);
    }
}
