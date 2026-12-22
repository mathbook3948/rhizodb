use std::cell::RefCell;
use std::collections::BTreeMap;

use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use super::*;

const ID: SegmentId = SegmentId {
    side: Side::Incoming,
    group: 3,
    segment: 5,
    rel_type: 9,
};

const LAST: usize = SEGMENT_SLOTS - 1;

const MIDDLE: usize = SEGMENT_SLOTS / 2;

fn is_corruption(error: &GraphError) -> bool {
    matches!(error, GraphError::Corrupt(_) | GraphError::Decode(_))
}

fn fails_with<T>(result: Result<T, GraphError>, expected: GraphError) -> bool {
    matches!(result, Err(error) if format!("{error:?}") == format!("{expected:?}"))
}

fn edge(relationship: u64, other: u64) -> Edge {
    Edge {
        relationship: RelationshipId(relationship),
        other: NodeId(other),
    }
}

fn borrowed(slots: &[(usize, Vec<Edge>)]) -> Vec<(usize, &[Edge])> {
    slots
        .iter()
        .map(|(position, edges)| (*position, edges.as_slice()))
        .collect()
}

fn encode(slots: &[(usize, Vec<Edge>)]) -> Vec<(Vec<u8>, Vec<u8>)> {
    encode_segment(&ID, &borrowed(slots)).unwrap()
}

fn decode(parts: &[(Vec<u8>, Vec<u8>)]) -> Vec<(usize, Vec<Edge>)> {
    let mut slots = Vec::new();
    for (key, bytes) in parts {
        slots.extend(PartRef::parse(key, bytes).unwrap().slots().unwrap());
    }
    slots
}

fn span_of(parts: &[(Vec<u8>, Vec<u8>)]) -> usize {
    match parse_key(&parts[0].0).unwrap().1 {
        Entry::Part { span, .. } => span,
        Entry::Delta(_) => panic!("a part key names a delta"),
    }
}

fn read_slot(
    stored: &BTreeMap<Vec<u8>, Vec<u8>>,
    position: usize,
) -> Result<Vec<Edge>, GraphError> {
    let mut read = SlotRead::default();
    let mut edges = Vec::new();
    for (key, value) in stored {
        let (_, entry) = parse_key(key)?;
        read.visit(entry, position, (key, value, &mut None), &mut |edge| {
            edges.push(edge)
        })?;
    }
    read.finish(&mut |edge| edges.push(edge))?;
    Ok(edges)
}

fn hub(edges: u64) -> Vec<Edge> {
    (0..edges)
        .map(|at| edge(1_000_000 + at * 3, at * 7919 % 1_000_003))
        .collect()
}

#[test]
fn a_segment_without_relationships_stores_no_part() {
    assert!(encode(&[]).is_empty());
    assert!(encode(&[(4, Vec::new())]).is_empty());
}

#[test]
fn a_segment_reads_back_every_slot_it_encodes() {
    let slots = vec![
        (0, vec![edge(0, 0)]),
        (1, vec![edge(5, 1), edge(6, 1), edge(9, 1)]),
        (MIDDLE, vec![edge(u64::MAX - 1, u64::MAX)]),
        (LAST, vec![edge(2, 4095), edge(3, 4096), edge(4, 4097)]),
    ];
    let parts = encode(&slots);
    assert_eq!(parts.len(), 1);
    assert_eq!(span_of(&parts), SEGMENT_SLOTS);
    assert_eq!(decode(&parts), slots);
}

#[test]
fn self_loops_and_parallel_relationships_keep_one_entry_each() {
    let node = ID.node_at(7).0;
    let slots = vec![(
        7,
        vec![edge(10, node), edge(11, node), edge(12, 99), edge(13, 99)],
    )];
    assert_eq!(decode(&encode(&slots)), slots);
}

#[test]
fn positions_at_the_edges_of_a_group_land_in_the_first_and_last_segment() {
    for (node, group, segment, position) in [
        (0, 0, 0, 0),
        (15, 0, 0, 15),
        (16, 0, 1, 0),
        (4095, 0, 255, 15),
        (4096, 1, 0, 0),
        (4097, 1, 0, 1),
    ] {
        let (id, at) = locate(Side::Outgoing, NodeId(node), 2);
        assert_eq!((id.group, id.segment, at), (group, segment, position));
        assert_eq!(id.node_at(at), NodeId(node));
    }
}

#[test]
fn a_full_segment_splits_into_parts_of_one_span_that_each_fit_a_page() {
    let slots: Vec<(usize, Vec<Edge>)> = (0..SEGMENT_SLOTS)
        .map(|position| {
            let first = position as u64 * 40;
            (
                position,
                (first..first + 20)
                    .map(|relationship| edge(relationship, relationship * 104_729))
                    .collect(),
            )
        })
        .collect();
    let parts = encode(&slots);
    assert!(parts.len() > 1);
    let span = span_of(&parts);
    for (key, bytes) in &parts {
        assert!(
            bytes.len() <= PART_BYTES,
            "a part holds {} bytes",
            bytes.len()
        );
        assert!(
            matches!(parse_key(key).unwrap().1, Entry::Part { span: held, .. } if held == span)
        );
    }
    let wider = encode_segment_by(&ID, &borrowed(&slots), span + 1);
    assert!(wider.iter().any(|(_, bytes)| bytes.len() > PART_BYTES));
    assert_eq!(decode(&parts), slots);
}

#[test]
fn a_hub_with_more_relationships_than_offsets_reach_gets_a_part_of_its_own() {
    let slots = vec![
        (0, vec![edge(1, 2)]),
        (MIDDLE, hub(70_000)),
        (LAST, vec![edge(5, 6)]),
    ];
    let parts = encode(&slots);
    assert_eq!(span_of(&parts), 1);
    assert_eq!(parts.len(), 3);
    let hub_part = &parts[1].1;
    assert!(hub_part.len() > usize::from(u16::MAX));
    assert_eq!(hub_part[FLAGS_AT], WIDE_OFFSETS);
    assert_eq!(decode(&parts), slots);
}

#[test]
fn wide_offsets_address_every_slot_of_a_part_past_sixty_four_kibibytes() {
    let slots = vec![(0, hub(20_000)), (1, vec![edge(7, 7)]), (2, hub(20_000))];
    let parts = encode_segment_by(&ID, &borrowed(&slots), SEGMENT_SLOTS);
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].1[FLAGS_AT], WIDE_OFFSETS);
    let part = PartRef::parse(&parts[0].0, &parts[0].1).unwrap();
    assert_eq!(part.slot(1).unwrap(), vec![edge(7, 7)]);
    assert_eq!(part.slot(2).unwrap(), hub(20_000));
}

#[test]
fn slots_given_out_of_order_are_refused() {
    let out_of_order = vec![(5, vec![edge(1, 1)]), (4, vec![edge(2, 2)])];
    assert!(encode_segment(&ID, &borrowed(&out_of_order)).is_err());
    let descending = vec![(5, vec![edge(2, 1), edge(1, 1)])];
    assert!(encode_segment(&ID, &borrowed(&descending)).is_err());
    let repeated = vec![(5, vec![edge(2, 1), edge(2, 1)])];
    assert!(encode_segment(&ID, &borrowed(&repeated)).is_err());
    let outside = vec![(SEGMENT_SLOTS, vec![edge(2, 1)])];
    assert!(encode_segment(&ID, &borrowed(&outside)).is_err());
}

#[test]
fn every_damaged_byte_of_a_part_is_caught() {
    let parts = encode(&[
        (3, vec![edge(4, 5), edge(300, 70_000)]),
        (9, vec![edge(1, 1)]),
    ]);
    let (key, bytes) = &parts[0];
    for at in 0..bytes.len() {
        for flip in [0x01, 0x80, 0xff] {
            let mut damaged = bytes.clone();
            damaged[at] ^= flip;
            let error = PartRef::parse(key, &damaged).unwrap_err();
            assert!(is_corruption(&error), "byte {at}: {error:?}");
        }
    }
    for len in 0..bytes.len() {
        assert!(PartRef::parse(key, &bytes[..len]).is_err(), "cut at {len}");
    }
    let mut longer = bytes.clone();
    longer.push(0);
    assert!(PartRef::parse(key, &longer).is_err());
}

#[test]
fn a_part_or_delta_read_under_another_key_is_caught() {
    let parts = encode(&[(3, vec![edge(4, 5)])]);
    let (key, bytes) = &parts[0];
    let mut other = key.clone();
    other[GROUP_AT + 7] ^= 1;
    assert!(fails_with(PartRef::parse(&other, bytes), CHECKSUM_MISMATCH));
    let change = Change {
        removed: [RelationshipId(4)].into_iter().collect(),
        added: [edge(8, 1)]
            .into_iter()
            .map(|edge| (edge.relationship, edge))
            .collect(),
    };
    let delta = change.encode(&ID.delta_key(3));
    assert_eq!(Change::parse(&ID.delta_key(3), &delta).unwrap(), change);
    assert!(fails_with(
        Change::parse(&ID.delta_key(4), &delta),
        CHECKSUM_MISMATCH
    ));
}

#[test]
fn every_damaged_byte_of_a_delta_is_caught() {
    let key = ID.delta_key(12);
    let change = Change {
        removed: [RelationshipId(4), RelationshipId(900)]
            .into_iter()
            .collect(),
        added: [edge(1_000, 3), edge(1_001, 300_000)]
            .into_iter()
            .map(|edge| (edge.relationship, edge))
            .collect(),
    };
    let bytes = change.encode(&key);
    for at in 0..bytes.len() {
        let mut damaged = bytes.clone();
        damaged[at] ^= 0x40;
        let error = Change::parse(&key, &damaged).unwrap_err();
        assert!(is_corruption(&error), "byte {at}: {error:?}");
    }
    for len in 0..bytes.len() {
        assert!(Change::parse(&key, &bytes[..len]).is_err(), "cut at {len}");
    }
}

fn sealed_delta(key: &[u8], body: &[u8]) -> Vec<u8> {
    let mut bytes = vec![LAYOUT_VERSION, 0, 0, 0, 0];
    bytes.extend_from_slice(body);
    seal(key, &mut bytes);
    bytes
}

#[test]
fn a_delta_that_changes_nothing_or_is_not_in_shortest_form_is_refused() {
    let key = ID.delta_key(1);
    assert!(Change::parse(&key, &sealed_delta(&key, &[0, 0])).is_err());
    assert!(Change::parse(&key, &sealed_delta(&key, &[1, 0x85, 0x00, 0])).is_err());
    assert!(Change::parse(&key, &sealed_delta(&key, &[2, 5, 0, 0])).is_err());
    assert!(Change::parse(&key, &sealed_delta(&key, &[1, 5, 0, 7])).is_err());
    assert_eq!(
        Change::parse(&key, &sealed_delta(&key, &[2, 5, 1, 0])).unwrap(),
        Change {
            removed: [RelationshipId(5), RelationshipId(6)].into_iter().collect(),
            added: Default::default(),
        }
    );
}

#[test]
fn a_part_whose_offsets_run_backwards_or_past_its_end_is_refused() {
    let id = ID;
    let key = id.part_key(4, 0);
    for offsets in [[3u16, 2, 4], [1, 2, 9]] {
        let mut bytes = vec![LAYOUT_VERSION, 0, 0, 0, 0, 0];
        for offset in offsets {
            bytes.extend_from_slice(&offset.to_le_bytes());
        }
        bytes.extend_from_slice(&[1, 1, 2, 1]);
        seal(&key, &mut bytes);
        assert!(PartRef::parse(&key, &bytes).is_err(), "{offsets:?}");
    }
}

#[test]
fn keys_that_name_no_entry_are_refused() {
    let mut bad_side = ID.delta_key(0);
    bad_side[SIDE_AT] = 2;
    let mut bad_position = ID.delta_key(0);
    bad_position[KIND_AT + 1] = SEGMENT_SLOTS as u8;
    let mut bad_kind = ID.delta_key(0);
    bad_kind[KIND_AT] = 2;
    let zero_span = ID.part_key(0, 0);
    let past_last = ID.part_key(4, 4);
    let wide_span = ID.part_key(SEGMENT_SLOTS + 1, 0);
    for key in [
        bad_side.to_vec(),
        bad_position.to_vec(),
        bad_kind.to_vec(),
        zero_span.to_vec(),
        past_last.to_vec(),
        wide_span.to_vec(),
        ID.prefix().to_vec(),
        ID.part_key(1, 0)[..16].to_vec(),
    ] {
        assert!(parse_key(&key).is_err(), "{key:?}");
    }
    assert_eq!(
        parse_key(&ID.part_key(4, 3)).unwrap(),
        (ID, Entry::Part { span: 4, index: 3 })
    );
    assert_eq!(
        parse_key(&ID.delta_key(LAST)).unwrap(),
        (ID, Entry::Delta(LAST))
    );
}

fn store(entries: impl IntoIterator<Item = (Vec<u8>, Vec<u8>)>) -> BTreeMap<Vec<u8>, Vec<u8>> {
    entries.into_iter().collect()
}

#[test]
fn a_read_merges_the_delta_of_a_slot_with_its_part() {
    let mut stored = store(encode(&[(2, vec![edge(1, 10), edge(4, 11), edge(9, 12)])]));
    let change = Change {
        removed: [RelationshipId(4)].into_iter().collect(),
        added: [edge(3, 20), edge(12, 21)]
            .into_iter()
            .map(|edge| (edge.relationship, edge))
            .collect(),
    };
    stored.insert(ID.delta_key(2).to_vec(), change.encode(&ID.delta_key(2)));
    assert_eq!(
        read_slot(&stored, 2).unwrap(),
        vec![edge(1, 10), edge(3, 20), edge(9, 12), edge(12, 21)]
    );
    assert_eq!(read_slot(&stored, 3).unwrap(), Vec::new());
}

#[test]
fn a_delta_adds_to_a_slot_whose_part_is_not_stored() {
    let mut stored = store(encode(&[(2, vec![edge(1, 10)])]));
    let change = Change {
        removed: Default::default(),
        added: [edge(5, 1)]
            .into_iter()
            .map(|edge| (edge.relationship, edge))
            .collect(),
    };
    stored.insert(
        ID.delta_key(LAST).to_vec(),
        change.encode(&ID.delta_key(LAST)),
    );
    assert_eq!(read_slot(&stored, LAST).unwrap(), vec![edge(5, 1)]);
}

#[test]
fn a_delta_that_does_not_amend_its_segment_is_caught() {
    let parts = encode(&[(2, vec![edge(1, 10), edge(4, 11)])]);
    for (position, change) in [
        (
            2,
            Change {
                removed: [RelationshipId(3)].into_iter().collect(),
                added: Default::default(),
            },
        ),
        (
            2,
            Change {
                removed: Default::default(),
                added: [edge(4, 11)]
                    .into_iter()
                    .map(|edge| (edge.relationship, edge))
                    .collect(),
            },
        ),
        (
            7,
            Change {
                removed: [RelationshipId(1)].into_iter().collect(),
                added: Default::default(),
            },
        ),
    ] {
        let mut stored = store(parts.clone());
        stored.insert(
            ID.delta_key(position).to_vec(),
            change.encode(&ID.delta_key(position)),
        );
        assert!(read_slot(&stored, position).is_err(), "{change:?}");
        let error = SegmentEdit::load(&ID, entries(&stored), &fetch_from(&stored)).unwrap_err();
        assert!(is_corruption(&error));
    }
}

#[test]
fn a_delta_without_parts_is_caught() {
    let change = Change {
        removed: Default::default(),
        added: [edge(5, 1)]
            .into_iter()
            .map(|edge| (edge.relationship, edge))
            .collect(),
    };
    let stored = store([(ID.delta_key(1).to_vec(), change.encode(&ID.delta_key(1)))]);
    assert!(fails_with(read_slot(&stored, 1), DELTA_WITHOUT_PARTS));
    assert!(fails_with(
        SegmentEdit::load(&ID, entries(&stored), &fetch_from(&stored)),
        DELTA_WITHOUT_PARTS
    ));
}

#[test]
fn parts_that_disagree_on_their_span_are_caught() {
    let slots = vec![(0, vec![edge(1, 1)]), (MIDDLE, vec![edge(2, 2)])];
    let mut stored = store(encode_segment_by(&ID, &borrowed(&slots), SEGMENT_SLOTS));
    stored.extend(encode_segment_by(&ID, &borrowed(&slots), MIDDLE));
    assert!(fails_with(read_slot(&stored, 0), SPANS_DISAGREE));
    assert!(fails_with(
        SegmentEdit::load(&ID, entries(&stored), &fetch_from(&stored)),
        SPANS_DISAGREE
    ));
}

fn entries(stored: &BTreeMap<Vec<u8>, Vec<u8>>) -> Vec<(Box<[u8]>, Lazy)> {
    stored
        .iter()
        .map(|(key, value)| (key.as_slice().into(), Lazy::of(Peek::Bytes(value))))
        .collect()
}

fn fetch_from(
    stored: &BTreeMap<Vec<u8>, Vec<u8>>,
) -> impl Fn(&[u8]) -> Result<Box<[u8]>, GraphError> + '_ {
    |key| {
        stored
            .get(key)
            .map(|value| value.as_slice().into())
            .ok_or(BAD_KEY)
    }
}

fn lays_out_as_slot_by_slot(edit: &SegmentEdit, stored: &BTreeMap<Vec<u8>, Vec<u8>>) {
    let fetch = fetch_from(stored);
    for kept in [edit.kept_deltas(), SlotSet::default()] {
        assert_eq!(
            edit.lay_out_again(&ID, kept, &fetch).ok(),
            edit.laid_out_slot_by_slot(&ID, kept, &fetch).ok(),
            "a segment laid out through one buffer differs from one laid out slot by slot"
        );
    }
}

fn apply(stored: &mut BTreeMap<Vec<u8>, Vec<u8>>, edit: SegmentEdit) -> bool {
    lays_out_as_slot_by_slot(&edit, stored);
    let flush = edit.flush(&ID, &fetch_from(stored)).unwrap();
    let is_part = |key: &[u8]| matches!(parse_key(key).unwrap().1, Entry::Part { .. });
    let rewrote = flush.delete.iter().any(|key| is_part(key))
        || flush.put.iter().any(|(key, _)| is_part(key));
    for key in flush.delete {
        assert!(stored.remove(&key).is_some(), "{key:?} is not stored");
    }
    stored.extend(flush.put);
    rewrote
}

fn load(stored: &BTreeMap<Vec<u8>, Vec<u8>>) -> SegmentEdit {
    SegmentEdit::load(&ID, entries(stored), &fetch_from(stored)).unwrap()
}

fn seen(edit: &SegmentEdit, stored: &BTreeMap<Vec<u8>, Vec<u8>>, position: usize) -> Vec<Edge> {
    let mut edges = Vec::new();
    edit.visit(position, &mut |edge| edges.push(edge), &fetch_from(stored))
        .unwrap();
    edges
}

#[test]
fn a_commit_to_a_segment_without_parts_writes_parts() {
    let mut stored = BTreeMap::new();
    let mut edit = load(&stored);
    edit.add(3, edge(1, 2));
    assert!(apply(&mut stored, edit));
    assert_eq!(read_slot(&stored, 3).unwrap(), vec![edge(1, 2)]);
    assert!(
        stored
            .keys()
            .all(|key| matches!(parse_key(key).unwrap().1, Entry::Part { .. }))
    );
}

#[test]
fn small_commits_write_deltas_until_the_segment_would_keep_too_many() {
    let mut stored = store(encode(&[(0, vec![edge(0, 0)])]));
    for position in 1..=MAX_DELTAS {
        let mut edit = load(&stored);
        edit.add(position, edge(position as u64, 1));
        assert!(!apply(&mut stored, edit), "commit {position} rewrote");
    }
    assert_eq!(stored.len(), 1 + MAX_DELTAS);
    let mut edit = load(&stored);
    edit.add(MAX_DELTAS + 1, edge(100, 1));
    assert!(apply(&mut stored, edit));
    assert_eq!(stored.len(), 1);
    for position in 0..=MAX_DELTAS {
        assert_eq!(read_slot(&stored, position).unwrap().len(), 1);
    }
}

#[test]
fn a_commit_beside_stored_deltas_writes_only_the_delta_it_changed() {
    let mut stored = store(encode(&[(0, vec![edge(0, 0)])]));
    for position in 1..MAX_DELTAS {
        let mut edit = load(&stored);
        edit.add(position, edge(position as u64, 1));
        apply(&mut stored, edit);
    }
    let mut edit = load(&stored);
    edit.add(MAX_DELTAS, edge(100, 1));
    let flush = edit.flush(&ID, &fetch_from(&stored)).unwrap();
    assert!(flush.delete.is_empty());
    let written: Vec<Vec<u8>> = flush.put.into_iter().map(|(key, _)| key).collect();
    assert_eq!(written, vec![ID.delta_key(MAX_DELTAS).to_vec()]);
}

#[test]
fn a_delta_that_grows_past_its_bound_folds_into_the_parts() {
    let mut stored = store(encode(&[(0, vec![edge(0, 0)])]));
    let mut next = 1u64;
    let mut folded = false;
    for _ in 0..200 {
        let mut edit = load(&stored);
        for _ in 0..5 {
            edit.add(9, edge(next, next * 1_000_003));
            next += 1;
        }
        if apply(&mut stored, edit) {
            folded = true;
            break;
        }
        let (key, bytes) = stored
            .iter()
            .find(|(key, _)| matches!(parse_key(key).unwrap().1, Entry::Delta(_)))
            .unwrap();
        assert!(bytes.len() <= DELTA_BYTES, "{key:?} holds {}", bytes.len());
    }
    assert!(folded);
    assert_eq!(read_slot(&stored, 9).unwrap().len() as u64, next - 1);
}

#[test]
fn undoing_a_change_in_a_later_commit_deletes_its_delta() {
    let mut stored = store(encode(&[(0, vec![edge(0, 0), edge(1, 0)])]));
    let mut edit = load(&stored);
    edit.remove(0, RelationshipId(1)).unwrap();
    edit.add(0, edge(2, 5));
    assert!(!apply(&mut stored, edit));
    assert_eq!(stored.len(), 2);
    let mut edit = load(&stored);
    edit.remove(0, RelationshipId(2)).unwrap();
    assert_eq!(seen(&edit, &stored, 0), vec![edge(0, 0)]);
    assert!(!apply(&mut stored, edit));
    assert_eq!(read_slot(&stored, 0).unwrap(), vec![edge(0, 0)]);
    assert_eq!(stored.len(), 2);
}

#[test]
fn removing_a_relationship_a_slot_does_not_hold_is_corruption() {
    let stored = store(encode(&[(0, vec![edge(0, 0)])]));
    for (position, relationship) in [(0, 1), (5, 0)] {
        let mut edit = load(&stored);
        edit.remove(position, RelationshipId(relationship)).unwrap();
        let mut seen = Vec::new();
        let read = edit.visit(position, &mut |edge| seen.push(edge), &fetch_from(&stored));
        assert!(is_corruption(&read.unwrap_err()));
        assert!(is_corruption(
            &edit.flush(&ID, &fetch_from(&stored)).unwrap_err()
        ));
    }
    let mut edit = load(&stored);
    edit.remove(0, RelationshipId(0)).unwrap();
    assert!(is_corruption(
        &edit.remove(0, RelationshipId(0)).unwrap_err()
    ));
}

#[test]
fn removing_every_relationship_of_a_segment_deletes_it_once_it_folds() {
    let slots: Vec<(usize, Vec<Edge>)> = (0..SEGMENT_SLOTS)
        .map(|at| (at, vec![edge(at as u64, 1)]))
        .collect();
    let mut stored = store(encode(&slots));
    let mut edit = load(&stored);
    for at in 0..SEGMENT_SLOTS {
        edit.remove(at, RelationshipId(at as u64)).unwrap();
    }
    assert!(apply(&mut stored, edit));
    assert!(stored.is_empty());
}

#[derive(Clone, Debug)]
enum Op {
    Add(usize, u64),
    Remove(usize, usize),
    Commit,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..SEGMENT_SLOTS, 0u64..5_000).prop_map(|(at, other)| Op::Add(at, other)),
        3 => (0..SEGMENT_SLOTS, any::<usize>()).prop_map(|(at, pick)| Op::Remove(at, pick)),
        1 => Just(Op::Commit),
    ]
}

fn hub_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..3usize, 0u64..5_000).prop_map(|(at, other)| Op::Add(at, other)),
        1 => (0..3usize, any::<usize>()).prop_map(|(at, pick)| Op::Remove(at, pick)),
        1 => Just(Op::Commit),
    ]
}

fn big_hub_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        6 => (0u64..5_000).prop_map(|other| Op::Add(0, other)),
        2 => (1..SEGMENT_SLOTS, 0u64..5_000).prop_map(|(at, other)| Op::Add(at, other)),
        1 => (0..SEGMENT_SLOTS, any::<usize>()).prop_map(|(at, pick)| Op::Remove(at, pick)),
        1 => Just(Op::Commit),
    ]
}

fn check_against_model(
    ops: &[Op],
    (bulk, hubs): (usize, usize),
    each_op: bool,
) -> Result<(), TestCaseError> {
    let mut model: BTreeMap<usize, Vec<Edge>> = BTreeMap::new();
    let mut stored = BTreeMap::new();
    let mut next = 0u64;
    for at in 0..bulk {
        model
            .entry(at % hubs)
            .or_default()
            .push(edge(next, next % 97));
        next += 1;
    }
    let slots: Vec<(usize, Vec<Edge>)> = model.clone().into_iter().collect();
    stored.extend(encode(&slots));
    let mut edit = load(&stored);
    for op in ops {
        match op {
            Op::Add(at, other) => {
                let added = edge(next, *other);
                next += 1 + next % 3;
                edit.add(*at, added);
                model.entry(*at).or_default().push(added);
            }
            Op::Remove(at, pick) => {
                let Some(edges) = model.get_mut(at).filter(|edges| !edges.is_empty()) else {
                    continue;
                };
                let removed = edges.remove(pick % edges.len());
                edit.remove(*at, removed.relationship).unwrap();
            }
            Op::Commit => {
                apply(&mut stored, std::mem::take(&mut edit));
                let deltas = stored
                    .keys()
                    .filter(|key| matches!(parse_key(key).unwrap().1, Entry::Delta(_)))
                    .count();
                prop_assert!(deltas <= MAX_DELTAS);
                prop_assert_eq!(stored.is_empty(), model.values().all(Vec::is_empty));
                edit = load(&stored);
            }
        }
        if each_op || matches!(op, Op::Commit) {
            for at in 0..SEGMENT_SLOTS {
                let expected = model.get(&at).cloned().unwrap_or_default();
                prop_assert_eq!(seen(&edit, &stored, at), expected);
            }
        }
    }
    apply(&mut stored, edit);
    for at in 0..SEGMENT_SLOTS {
        let expected = model.get(&at).cloned().unwrap_or_default();
        prop_assert_eq!(read_slot(&stored, at).unwrap(), expected);
    }
    let parts: Vec<(Vec<u8>, Vec<u8>)> = stored
        .iter()
        .filter(|(key, _)| matches!(parse_key(key).unwrap().1, Entry::Part { .. }))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let slots = decode(&parts);
    prop_assert_eq!(encode(&slots), parts);
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(crate::test_scale::cases(8)))]

    #[test]
    fn a_few_segment_edits_read_and_store_what_a_model_holds(ops in prop::collection::vec(op(), 0..120)) {
        check_against_model(&ops, (0, 3), true)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(crate::test_scale::cases(64)))]

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn a_segment_edit_reads_and_stores_what_a_model_holds(ops in prop::collection::vec(op(), 0..120)) {
        check_against_model(&ops, (0, 3), true)?;
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn a_segment_edit_keeps_hubs_as_a_model_does(ops in prop::collection::vec(hub_op(), 0..60), bulk in 0usize..3_000) {
        check_against_model(&ops, (bulk, 3), true)?;
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn a_segment_edit_keeps_a_hub_past_half_a_part_as_a_model_does(
        ops in prop::collection::vec(big_hub_op(), 0..1_200),
        bulk in 16_000usize..48_000,
    ) {
        check_against_model(&ops, (bulk, 1), false)?;
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn any_segment_encodes_canonically_and_reads_back(
        slots in prop::collection::btree_map(
            0..SEGMENT_SLOTS,
            prop::collection::btree_map(any::<u64>(), any::<u64>(), 1..40),
            0..=SEGMENT_SLOTS,
        )
    ) {
        let slots: Vec<(usize, Vec<Edge>)> = slots
            .into_iter()
            .map(|(at, edges)| (at, edges.into_iter().map(|(rel, other)| edge(rel, other)).collect()))
            .collect();
        let parts = encode(&slots);
        let span = if parts.is_empty() { 1 } else { span_of(&parts) };
        for (key, bytes) in &parts {
            prop_assert!(span == 1 || bytes.len() <= PART_BYTES);
            let held = matches!(parse_key(key).unwrap().1, Entry::Part { span: held, .. } if held == span);
            prop_assert!(held);
        }
        prop_assert_eq!(decode(&parts), slots.clone());
        let stored = store(parts);
        for (at, edges) in &slots {
            prop_assert_eq!(&read_slot(&stored, *at).unwrap(), edges);
        }
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn a_damaged_part_never_reads_as_other_relationships(
        slots in prop::collection::btree_map(
            0..SEGMENT_SLOTS,
            prop::collection::btree_map(0u64..100_000, 0u64..100_000, 1..8),
            1..20,
        ),
        at in any::<usize>(),
        flip in 1u8..,
    ) {
        let slots: Vec<(usize, Vec<Edge>)> = slots
            .into_iter()
            .map(|(at, edges)| (at, edges.into_iter().map(|(rel, other)| edge(rel, other)).collect()))
            .collect();
        let parts = encode(&slots);
        let (key, bytes) = &parts[at % parts.len()];
        let mut damaged = bytes.clone();
        let byte = at % damaged.len();
        damaged[byte] ^= flip;
        prop_assert!(PartRef::parse(key, &damaged).is_err());
    }
}

#[test]
fn a_small_commit_that_removes_the_last_relationships_deletes_the_segment() {
    let mut stored = store(encode(&[
        (0, vec![edge(0, 0)]),
        (9, vec![edge(1, 0), edge(2, 0)]),
    ]));
    let mut edit = load(&stored);
    edit.remove(9, RelationshipId(2)).unwrap();
    assert!(!apply(&mut stored, edit));
    let mut edit = load(&stored);
    edit.remove(0, RelationshipId(0)).unwrap();
    assert!(!apply(&mut stored, edit));
    let mut edit = load(&stored);
    edit.remove(9, RelationshipId(1)).unwrap();
    assert!(apply(&mut stored, edit));
    assert!(stored.is_empty());
}

#[test]
fn a_commit_that_removes_every_relationship_of_a_segment_with_a_hub_deletes_the_segment() {
    for beside in [2, MAX_DELTAS + 2] {
        let mut slots = vec![(0, hub(400))];
        slots.extend((1..=beside).map(|at| (at, vec![edge(at as u64, 1)])));
        let mut stored = store(encode(&slots));
        assert!(stored[ID.part_key(1, 0).as_slice()].len() > PART_BYTES);
        let mut edit = load(&stored);
        for (at, edges) in &slots {
            for edge in edges {
                edit.remove(*at, edge.relationship).unwrap();
            }
        }
        assert!(apply(&mut stored, edit));
        assert_eq!(stored, BTreeMap::new(), "{beside} slots beside the hub");
    }
}

#[test]
fn a_commit_that_removes_every_relationship_of_a_hub_deletes_its_part_and_keeps_no_delta() {
    for beside in [2, MAX_DELTAS + 2] {
        let mut slots = vec![(0, hub(400))];
        slots.extend((1..=beside).map(|at| (at, vec![edge(at as u64, 1)])));
        let mut stored = store(encode(&slots));
        let mut edit = load(&stored);
        for edge in hub(400) {
            edit.remove(0, edge.relationship).unwrap();
        }
        for at in 1..beside {
            edit.add(at, edge(100 + at as u64, 2));
        }
        apply(&mut stored, edit);
        let kept: Vec<(usize, Vec<Edge>)> = (1..=beside)
            .map(|at| {
                let mut edges = vec![edge(at as u64, 1)];
                edges.extend((at < beside).then(|| edge(100 + at as u64, 2)));
                (at, edges)
            })
            .collect();
        assert_eq!(
            stored,
            store(encode(&kept)),
            "{beside} slots beside the hub"
        );
    }
}

#[test]
fn a_segment_an_earlier_release_left_with_an_emptied_hub_part_is_found_and_laid_out_again() {
    let emptying = Change {
        removed: hub(400).iter().map(|edge| edge.relationship).collect(),
        added: AddedEdges::default(),
    };
    let delta_key = ID.delta_key(0).to_vec();
    for beside in [Vec::new(), vec![(3, vec![edge(3, 1)])]] {
        let mut slots = vec![(0, hub(400))];
        slots.extend(beside.clone());
        let mut stored = store(encode(&slots));
        assert!(
            !load(&stored)
                .holds_an_emptied_part(&fetch_from(&stored))
                .unwrap()
        );
        stored.insert(delta_key.clone(), emptying.encode(&delta_key));
        let mut edit = load(&stored);
        assert!(edit.holds_an_emptied_part(&fetch_from(&stored)).unwrap());
        edit.drop_emptied_parts();
        apply(&mut stored, edit);
        assert_eq!(stored, store(encode(&beside)));
    }
}

#[test]
fn a_hub_whose_stored_delta_leaves_it_relationships_holds_no_emptied_part() {
    let mut removed = hub(400);
    let left = removed.pop().unwrap();
    let mut stored = store(encode(&[(0, hub(400))]));
    let mut edit = load(&stored);
    for edge in removed {
        edit.remove(0, edge.relationship).unwrap();
    }
    assert!(!apply(&mut stored, edit));
    let before = stored.clone();
    let mut edit = load(&stored);
    assert!(!edit.holds_an_emptied_part(&fetch_from(&stored)).unwrap());
    edit.drop_emptied_parts();
    apply(&mut stored, edit);
    assert_eq!(stored, before);
    assert_eq!(read_slot(&stored, 0).unwrap(), vec![left]);
}

#[test]
fn a_fold_beside_a_hub_writes_only_the_parts_that_change() {
    let mut slots = vec![(0, hub(5_000))];
    slots.extend((1..SEGMENT_SLOTS).map(|at| (at, vec![edge(at as u64, 1)])));
    let mut stored = store(encode(&slots));
    let hub_key = ID.part_key(1, 0).to_vec();
    let hub_part = stored.get(&hub_key).cloned().unwrap();
    let mut edit = load(&stored);
    for at in 1..=MAX_DELTAS + 1 {
        edit.add(at, edge(100_000 + at as u64, 2));
    }
    let flush = edit.flush(&ID, &fetch_from(&stored)).unwrap();
    assert!(flush.put.iter().all(|(key, _)| *key != hub_key));
    assert!(flush.delete.iter().all(|key| *key != hub_key));
    assert!(!flush.put.is_empty());
    for key in flush.delete {
        stored.remove(&key);
    }
    stored.extend(flush.put);
    assert_eq!(stored.get(&hub_key), Some(&hub_part));
    assert_eq!(read_slot(&stored, 0).unwrap(), hub(5_000));
    assert_eq!(
        read_slot(&stored, 3).unwrap(),
        vec![edge(3, 1), edge(100_003, 2)]
    );
    let parts: Vec<Stored> = stored
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    assert_eq!(encode(&decode(&parts)), parts);
}

fn is_part(key: &[u8]) -> bool {
    matches!(parse_key(key).unwrap().1, Entry::Part { .. })
}

fn commit_reading(
    stored: &mut BTreeMap<Vec<u8>, Vec<u8>>,
    fetched: &RefCell<Vec<Vec<u8>>>,
    change: impl FnOnce(&mut SegmentEdit),
) -> bool {
    let flush = {
        let held = &*stored;
        let fetch = |key: &[u8]| {
            fetched.borrow_mut().push(key.to_vec());
            fetch_from(held)(key)
        };
        let mut edit = SegmentEdit::load(&ID, entries(held), &fetch).unwrap();
        change(&mut edit);
        edit.flush(&ID, &fetch).unwrap()
    };
    let rewrote = flush.put.iter().any(|(key, _)| is_part(key));
    for key in flush.delete {
        assert!(stored.remove(&key).is_some(), "{key:?} is not stored");
    }
    stored.extend(flush.put);
    rewrote
}

#[test]
fn commits_beside_a_hub_neither_read_nor_write_the_hub_part() {
    let mut slots = vec![(0, hub(5_000))];
    slots.extend((1..SEGMENT_SLOTS).map(|at| (at, vec![edge(at as u64, 1)])));
    let mut stored = store(encode(&slots));
    let hub_key = ID.part_key(1, 0).to_vec();
    let hub_part = stored.get(&hub_key).cloned().unwrap();
    let fetched = RefCell::new(Vec::new());
    let mut expected: BTreeMap<usize, Vec<Edge>> = slots.into_iter().collect();
    let mut folds = 0;
    for commit in 0..60usize {
        let at = if commit % 4 == 0 {
            0
        } else {
            1 + commit % (SEGMENT_SLOTS - 1)
        };
        let added = edge(2_000_000 + commit as u64, 2);
        expected.entry(at).or_default().push(added);
        let delete = (commit % 7 == 6 && at != 0).then(|| expected.get_mut(&at).unwrap().remove(0));
        folds += usize::from(commit_reading(&mut stored, &fetched, |edit| {
            edit.add(at, added);
            if let Some(gone) = delete {
                edit.remove(at, gone.relationship).unwrap();
            }
        }));
        for (position, edges) in &expected {
            assert_eq!(&read_slot(&stored, *position).unwrap(), edges);
        }
    }
    assert!(
        folds > 3,
        "the neighbours folded their deltas {folds} times"
    );
    assert!(stored.contains_key(ID.delta_key(0).as_slice()));
    assert_eq!(stored.get(&hub_key), Some(&hub_part));
    assert!(fetched.borrow().iter().all(|key| *key != hub_key));
}

#[test]
fn a_hub_gaining_one_relationship_a_commit_lets_its_delta_grow_with_its_part() {
    let mut stored = store(encode(&[(0, hub(50_000)), (1, vec![edge(1, 1)])]));
    let hub_key = ID.part_key(1, 0).to_vec();
    let fetched = RefCell::new(Vec::new());
    let mut expected = hub(50_000);
    let mut rewrites = 0;
    let mut largest = 0;
    let commits = 2_000;
    for at in 0..commits {
        let added = edge(2_000_000 + at as u64, 7);
        expected.push(added);
        if commit_reading(&mut stored, &fetched, |edit| edit.add(0, added)) {
            rewrites += 1;
        }
        let part = stored.get(&hub_key).unwrap().len();
        if let Some(delta) = stored.get(ID.delta_key(0).as_slice()) {
            assert!(
                delta.len() <= delta_bound(part),
                "{} over {part}",
                delta.len()
            );
            largest = largest.max(delta.len());
        }
    }
    assert!(
        largest > DELTA_BYTES,
        "the largest delta held {largest} bytes"
    );
    assert!(
        (1..=commits / (DELTA_BYTES / 2) / 2).contains(&rewrites),
        "the hub part was written {rewrites} times"
    );
    let reads = fetched
        .borrow()
        .iter()
        .filter(|key| **key == hub_key)
        .count();
    assert_eq!(reads, rewrites);
    assert_eq!(read_slot(&stored, 0).unwrap(), expected);
    assert_eq!(read_slot(&stored, 1).unwrap(), vec![edge(1, 1)]);
}

#[derive(Clone, Debug)]
enum Piece {
    One(u64, u32, u64),
    Slot {
        rel_type: u32,
        skip: Option<u64>,
        stored: Vec<(u64, u64)>,
        removed: Vec<bool>,
        added: Vec<(u64, u64)>,
    },
}

fn piece() -> impl Strategy<Value = Piece> {
    prop_oneof![
        (any::<u64>(), 0u32..4, 0u64..6)
            .prop_map(|(id, rel_type, other)| Piece::One(id, rel_type, other)),
        (
            0u32..4,
            proptest::option::of(0u64..6),
            proptest::collection::btree_map(0u64..100_000, 0u64..6, 0..200),
            proptest::collection::vec(any::<bool>(), 200),
            proptest::collection::btree_map(0u64..100_000, 0u64..6, 0..6),
        )
            .prop_map(|(rel_type, skip, stored, removed, added)| Piece::Slot {
                rel_type,
                skip,
                added: added
                    .into_iter()
                    .filter(|(id, _)| !stored.contains_key(id))
                    .collect(),
                stored: stored.into_iter().collect(),
                removed,
            }),
    ]
}

fn feed(pieces: &[Piece], found: &mut impl FoundAdjacent) {
    for piece in pieces {
        match piece {
            Piece::One(id, rel_type, other) => found.adjacent(Adjacent {
                relationship: RelationshipId(*id),
                rel_type: Token::new(*rel_type),
                other: NodeId(*other),
            }),
            Piece::Slot {
                rel_type,
                skip,
                stored,
                removed,
                added,
            } => {
                let edges: Vec<Edge> = stored.iter().map(|(id, other)| edge(*id, *other)).collect();
                let mut encoded = Vec::new();
                put_edges(&mut encoded, &edges);
                let change = Change {
                    removed: edges
                        .iter()
                        .zip(removed)
                        .filter(|(_, removed)| **removed)
                        .map(|(edge, _)| edge.relationship)
                        .collect(),
                    added: added
                        .iter()
                        .map(|(id, other)| (RelationshipId(*id), edge(*id, *other)))
                        .collect(),
                };
                found
                    .slot(StoredSlot {
                        rel_type: *rel_type,
                        skip: skip.map(NodeId),
                        encoded: &encoded,
                        change: (!change.is_empty()).then_some(&change),
                    })
                    .unwrap();
            }
        }
    }
}

proptest! {
    #[test]
    fn relationships_read_as_a_reader_takes_them_match_the_ones_read_at_once(
        pieces in proptest::collection::vec(piece(), 0..8),
        taken in 0usize..600,
    ) {
        let mut at_once = Vec::new();
        feed(&pieces, &mut at_once);
        let mut lazily = Adjacents::default();
        feed(&pieces, &mut lazily);
        let mut one_by_one = Vec::new();
        while let Some(adjacent) = lazily.next().unwrap() {
            one_by_one.push(adjacent);
        }
        prop_assert_eq!(&one_by_one, &at_once);
        lazily.clear();
        feed(&pieces, &mut lazily);
        let mut first = Vec::new();
        for _ in 0..taken {
            match lazily.next().unwrap() {
                Some(adjacent) => first.push(adjacent),
                None => break,
            }
        }
        first.extend_from_slice(lazily.rest().unwrap());
        prop_assert_eq!(&first, &at_once);
    }
}

#[test]
fn a_change_that_removes_a_relationship_its_slot_does_not_hold_fails_once_a_reader_reaches_it() {
    let stored: Vec<Edge> = (0..DECODED_AT_ONCE as u64)
        .map(|at| edge(4 + at * 1000, 1))
        .collect();
    let mut encoded = Vec::new();
    put_edges(&mut encoded, &stored);
    let change = Change {
        removed: [RelationshipId(7)].into_iter().collect(),
        added: Default::default(),
    };
    let slot = StoredSlot {
        rel_type: 0,
        skip: None,
        encoded: &encoded,
        change: Some(&change),
    };
    let mut lazily = Adjacents::default();
    lazily.slot(slot).unwrap();
    assert_eq!(
        lazily.next().unwrap().map(|found| found.relationship),
        Some(RelationshipId(4))
    );
    assert!(fails_with(lazily.next(), DELTA_DISAGREES));
    let mut at_once = Vec::new();
    assert!(fails_with(at_once.slot(slot), DELTA_DISAGREES));
}

#[test]
fn added_edges_stay_ascending_whatever_order_they_come_and_go_in() {
    let edge = |id: u64| Edge {
        relationship: RelationshipId(id),
        other: NodeId(id + 100),
    };
    let ids =
        |added: &AddedEdges| -> Vec<u64> { added.values().map(|e| e.relationship.0).collect() };
    let mut added = AddedEdges::default();
    for id in [3, 5, 8] {
        added.insert(edge(id));
    }
    assert!(matches!(added, AddedEdges::Ascending(_)));
    assert_eq!(added.remove(RelationshipId(8)), Some(edge(8)));
    assert_eq!(added.remove(RelationshipId(9)), None);
    assert!(matches!(added, AddedEdges::Ascending(_)));
    assert_eq!(added.remove(RelationshipId(4)), None);
    assert!(matches!(added, AddedEdges::Ascending(_)));
    let ascending = added.clone();
    assert_eq!(added.remove(RelationshipId(3)), Some(edge(3)));
    assert!(matches!(added, AddedEdges::Ordered(_)));
    added.insert(edge(3));
    assert_eq!(added, ascending);
    added.insert(edge(1));
    added.insert(edge(9));
    assert_eq!(added.remove(RelationshipId(3)), Some(edge(3)));
    assert_eq!(ids(&added), [1, 5, 9]);
    assert_eq!(added.values().len(), 3);
}
