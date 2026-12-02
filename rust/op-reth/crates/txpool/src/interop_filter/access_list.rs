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
use std::collections::HashSet;

/// Most accesses (executing messages) one transaction may declare, repeats included. Matches
/// op-interop-filter's default `--max-access-entries`.
pub const MAX_ACCESS_ENTRIES: usize = 64;

/// First byte of the inbox entry that ends an access.
const CHECKSUM_ENTRY_PREFIX: u8 = 3;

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

/// Returns the inbox entries with repeated accesses removed, or `None` if they declare more than
/// [`MAX_ACCESS_ENTRIES`] accesses.
///
/// The filter checks each access against its source block, and a transaction it rejects pays
/// nothing, so repeats only add unpaid work. An access is a run of entries ending in a checksum
/// entry; entries after the last checksum are forwarded as they are, for the filter to reject.
pub(crate) fn dedup_inbox_entries(entries: &[B256]) -> Option<Vec<B256>> {
    // An access spans at most three entries, so this also bounds lists with few checksum entries.
    if entries.len() > 3 * MAX_ACCESS_ENTRIES {
        return None;
    }
    let mut seen = HashSet::new();
    let mut deduped = Vec::with_capacity(entries.len());
    let mut accesses = 0;
    let mut start = 0;
    for (i, entry) in entries.iter().enumerate() {
        if entry[0] != CHECKSUM_ENTRY_PREFIX {
            continue;
        }
        accesses += 1;
        if accesses > MAX_ACCESS_ENTRIES {
            return None;
        }
        let access = &entries[start..=i];
        if seen.insert(access) {
            deduped.extend_from_slice(access);
        }
        start = i + 1;
    }
    deduped.extend_from_slice(&entries[start..]);
    Some(deduped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::b256;

    fn entry(prefix: u8, tag: u8) -> B256 {
        let mut b = B256::ZERO;
        b[0] = prefix;
        b[31] = tag;
        b
    }

    /// An access: a lookup entry, then a checksum entry.
    fn access(tag: u8) -> [B256; 2] {
        [entry(1, tag), entry(3, tag)]
    }

    #[test]
    fn dedup_removes_repeated_accesses() {
        let (a, b) = (access(1), access(2));
        let entries = [a, a, b, a].concat();
        assert_eq!(dedup_inbox_entries(&entries), Some([a, b].concat()));
    }

    #[test]
    fn dedup_groups_chain_id_extension_with_its_access() {
        let extended = [entry(1, 1), entry(2, 9), entry(3, 1)];
        let entries = [extended.as_slice(), &access(1), &extended].concat();
        assert_eq!(dedup_inbox_entries(&entries), Some([extended.as_slice(), &access(1)].concat()));
    }

    #[test]
    fn dedup_keeps_accesses_that_differ_only_in_checksum() {
        let entries = [entry(1, 1), entry(3, 1), entry(1, 1), entry(3, 2)];
        assert_eq!(dedup_inbox_entries(&entries), Some(entries.to_vec()));
    }

    #[test]
    fn dedup_forwards_a_trailing_partial_access_unchanged() {
        let entries = [access(1).as_slice(), &access(1), &[entry(1, 2)]].concat();
        assert_eq!(
            dedup_inbox_entries(&entries),
            Some([access(1).as_slice(), &[entry(1, 2)]].concat())
        );
    }

    /// Shared with `TestAccessListGroupingGoldenVector` in op-core/interop/messages, which checks
    /// that Go's `ParseAccess` ends each access at the same entries this module splits on.
    #[test]
    fn dedup_matches_go_parse_access_golden_vector() {
        let a = [
            b256!("0x010000000000000000000384000000000000000a000000000000006400000001"),
            b256!("0x03a418307418e6e69c1dc27733da847421e82ab751a94fa56c2abb38f7e8a929"),
        ];
        let b = [
            b256!("0x0100000023e20ce5d3c83df8000000000000000b000000000000006500000002"),
            b256!("0x0200000000000000000000000000000000000000000000000000000087bf8321"),
            b256!("0x03611ccd97dc8ea691bf70776249814631a07051d7c6a069f0462c4248bbc066"),
        ];
        let partial = [a[0]];
        let entries = [a.as_slice(), &b, &a, &b, &partial].concat();

        assert_eq!(dedup_inbox_entries(&entries), Some([a.as_slice(), &b, &partial].concat()));
    }

    #[test]
    fn cap_counts_repeats() {
        let at_cap = access(1).repeat(MAX_ACCESS_ENTRIES);
        assert_eq!(dedup_inbox_entries(&at_cap), Some(access(1).to_vec()));

        let over_cap = access(1).repeat(MAX_ACCESS_ENTRIES + 1);
        assert_eq!(dedup_inbox_entries(&over_cap), None);
    }

    #[test]
    fn cap_bounds_entries_without_checksums() {
        let at_bound = vec![entry(1, 1); 3 * MAX_ACCESS_ENTRIES];
        assert_eq!(dedup_inbox_entries(&at_bound), Some(at_bound.clone()));

        let over_bound = vec![entry(1, 1); 3 * MAX_ACCESS_ENTRIES + 1];
        assert_eq!(dedup_inbox_entries(&over_bound), None);
    }
}
