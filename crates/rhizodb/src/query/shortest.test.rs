use super::*;

fn walks(search: &mut Shortest, end: NodeId) -> Vec<Vec<(u64, u64)>> {
    let mut found = Vec::new();
    search.first_walk(end);
    loop {
        found.push(
            search
                .walk()
                .map(|(relationship, node)| (relationship.0, node.0))
                .collect(),
        );
        if !search.next_walk() {
            return found;
        }
    }
}

#[test]
fn every_way_back_through_the_layers_is_a_shortest_walk() {
    let mut search = Shortest::default();
    search.begin(Selector::AllShortest, NodeId(0), Circuits::None);
    assert!(search.reach(NodeId(0), RelationshipId(10), NodeId(1)));
    assert!(search.reach(NodeId(0), RelationshipId(11), NodeId(2)));
    assert!(!search.reach(NodeId(0), RelationshipId(12), NodeId(0)));
    assert!(search.advance());
    assert_eq!(search.depth(), 1);
    assert!(search.reach(NodeId(1), RelationshipId(13), NodeId(3)));
    assert!(search.reach(NodeId(2), RelationshipId(14), NodeId(3)));
    assert!(search.reach(NodeId(2), RelationshipId(15), NodeId(3)));
    assert!(!search.reach(NodeId(3), RelationshipId(16), NodeId(1)));
    assert!(search.advance());
    assert!(search.reach(NodeId(3), RelationshipId(17), NodeId(4)));
    assert!(search.advance());

    let mut found = walks(&mut search, NodeId(4));
    found.sort();
    assert_eq!(
        found,
        [
            vec![(10, 1), (13, 3), (17, 4)],
            vec![(11, 2), (14, 3), (17, 4)],
            vec![(11, 2), (15, 3), (17, 4)],
        ]
    );
    assert_eq!(walks(&mut search, NodeId(1)), [vec![(10, 1)]]);
    assert_eq!(walks(&mut search, NodeId(0)), [Vec::new()]);
}

#[test]
fn a_search_begun_again_forgets_what_it_reached() {
    let mut search = Shortest::default();
    search.begin(Selector::AnyShortest, NodeId(0), Circuits::None);
    search.reach(NodeId(0), RelationshipId(1), NodeId(1));
    search.advance();
    search.begin(Selector::AnyShortest, NodeId(1), Circuits::None);
    assert_eq!(search.next_end(), Some(NodeId(1)));
    assert_eq!(search.next_end(), None);
    assert!(search.reach(NodeId(1), RelationshipId(1), NodeId(0)));
    assert!(search.advance());
    assert_eq!(walks(&mut search, NodeId(0)), [vec![(1, 0)]]);
}

#[test]
fn any_shortest_keeps_only_the_first_way_to_a_node() {
    let mut search = Shortest::default();
    search.begin(Selector::AnyShortest, NodeId(0), Circuits::None);
    assert!(search.reach(NodeId(0), RelationshipId(10), NodeId(1)));
    assert!(search.reach(NodeId(0), RelationshipId(11), NodeId(2)));
    assert!(search.advance());
    assert!(search.reach(NodeId(1), RelationshipId(12), NodeId(3)));
    assert!(!search.reach(NodeId(2), RelationshipId(13), NodeId(3)));
    assert!(search.advance());

    assert_eq!(search.links.len(), 3);
    assert_eq!(walks(&mut search, NodeId(3)), [vec![(10, 1), (12, 3)]]);
}

#[test]
fn a_confined_search_keeps_its_end_and_tells_which_nodes_it_may_reach() {
    let mut search = Shortest::default();
    search.begin(Selector::AllShortest, NodeId(0), Circuits::None);
    assert!(search.reach(NodeId(0), RelationshipId(10), NodeId(1)));
    assert!(search.reach(NodeId(0), RelationshipId(11), NodeId(2)));
    assert!(search.advance());
    assert!(search.reach(NodeId(1), RelationshipId(12), NodeId(3)));
    assert!(search.reach(NodeId(2), RelationshipId(13), NodeId(3)));
    assert!(search.advance());
    assert_eq!(search.layer(), [NodeId(3)]);
    assert_eq!(search.depth_of(NodeId(3)), Some(2));
    assert_eq!(search.depth_of(NodeId(4)), None);
    let mut froms: Vec<NodeId> = search.froms(NodeId(3)).collect();
    froms.sort();
    assert_eq!(froms, [NodeId(1), NodeId(2)]);
    assert_eq!(search.froms(NodeId(0)).count(), 0);

    search.goal = Some(NodeId(3));
    search.scanned = 9;
    assert!(!search.confined());
    assert!(search.keeps(NodeId(7)));
    search.confine([NodeId(0), NodeId(1), NodeId(3)].into_iter().collect());
    assert!(search.confined());
    assert_eq!(search.goal, Some(NodeId(3)));
    assert_eq!(search.layer(), [NodeId(0)]);
    assert_eq!(search.depth_of(NodeId(3)), None);
    assert!(search.keeps(NodeId(1)));
    assert!(!search.keeps(NodeId(2)));
    search.begin(Selector::AnyShortest, NodeId(0), Circuits::None);
    assert!(!search.confined());
    assert_eq!(search.goal, None);
}

fn diamond(width: u64) -> ([Shortest; 2], Vec<NodeId>) {
    let (start, end) = (NodeId(0), NodeId(width + 1));
    let mut sides = [Shortest::default(), Shortest::default()];
    sides[0].begin(Selector::AllShortest, start, Circuits::None);
    sides[1].begin(Selector::AllShortest, end, Circuits::None);
    for middle in 1..=width {
        assert!(sides[0].reach(start, RelationshipId(middle), NodeId(middle)));
        assert!(sides[1].reach(end, RelationshipId(width + middle), NodeId(middle)));
    }
    assert!(sides[0].reach(start, RelationshipId(3 * width), NodeId(width + 2)));
    assert!(sides[0].advance());
    assert!(sides[1].advance());
    let met = (1..=width).map(NodeId).collect();
    (sides, met)
}

#[test]
fn the_nodes_between_two_searches_are_those_on_a_way_back_from_where_they_met() {
    let (sides, met) = diamond(40);
    let kept = between(&sides, &met, |_| true).expect("everything fits");
    let mut kept: Vec<u64> = kept.into_iter().map(|node| node.0).collect();
    kept.sort_unstable();
    assert_eq!(kept, (0..=41).collect::<Vec<u64>>());
}

#[test]
fn the_nodes_between_two_searches_are_counted_as_they_grow_and_given_up_once_they_do_not_fit() {
    let (sides, met) = diamond(5_000);
    let mut asked = Vec::new();
    let kept = between(&sides, &met, |bytes| {
        asked.push(bytes);
        true
    })
    .expect("everything fits");
    let most = asked.iter().copied().max().expect("the set was counted");
    assert!(most >= kept.capacity() * (size_of::<NodeId>() + 1));
    assert!(asked[0] >= met.len() * size_of::<NodeId>());
    assert!(asked.len() > 2, "the set was counted only {asked:?}");

    let mut asked = 0;
    let refused = between(&sides, &met, |bytes| {
        asked += 1;
        bytes < most / 2
    });
    assert!(refused.is_none());
    assert!(asked > 1);
}

#[test]
fn a_search_one_way_keeps_the_relationships_that_lead_back_to_its_start() {
    let mut search = Shortest::default();
    search.begin(Selector::AllShortest, NodeId(0), Circuits::Directed);
    assert_eq!(search.depth_of(NodeId(0)), None);
    assert!(search.reach(NodeId(0), RelationshipId(10), NodeId(1)));
    assert!(search.reach(NodeId(0), RelationshipId(11), NodeId(2)));
    assert!(search.advance());
    assert!(search.reach(NodeId(1), RelationshipId(12), NodeId(0)));
    assert!(search.reach(NodeId(2), RelationshipId(13), NodeId(0)));
    assert!(search.advance());
    assert!(!search.reach(NodeId(0), RelationshipId(10), NodeId(1)));

    assert_eq!(search.depth_of(NodeId(0)), Some(2));
    assert_eq!(search.next_end(), Some(NodeId(0)));
    assert_eq!(search.next_end(), None);
    let mut found = walks(&mut search, NodeId(0));
    found.sort();
    assert_eq!(found, [vec![(10, 1), (12, 0)], vec![(11, 2), (13, 0)]]);
    assert_eq!(walks(&mut search, NodeId(1)), [vec![(10, 1)]]);
    assert!(!search.circles_next());
}

#[test]
fn a_search_either_way_never_closes_a_circuit_over_the_relationship_it_left_by() {
    let mut search = Shortest::default();
    search.begin(Selector::AllShortest, NodeId(0), Circuits::UndirectedOnly);
    assert!(search.circling());
    assert_eq!(search.layer_node(0), Some(NodeId(0)));
    assert!(search.reach(NodeId(0), RelationshipId(10), NodeId(1)));
    assert!(search.reach(NodeId(0), RelationshipId(11), NodeId(2)));
    assert!(search.advance());
    assert_eq!(search.next_end(), None);
    assert_eq!(search.layer_node(0), Some(NodeId(1)));
    assert!(!search.reach(NodeId(1), RelationshipId(10), NodeId(0)));
    assert!(search.reach(NodeId(1), RelationshipId(12), NodeId(2)));
    assert_eq!(search.layer_node(1), Some(NodeId(2)));
    assert!(!search.reach(NodeId(2), RelationshipId(11), NodeId(0)));
    assert!(search.reach(NodeId(2), RelationshipId(12), NodeId(1)));
    assert!(!search.last_layer);
    assert!(search.advance());
    assert_eq!(search.layer_node(0), Some(NodeId(2)));
    assert!(search.reach(NodeId(2), RelationshipId(11), NodeId(0)));
    assert_eq!(search.layer_node(1), Some(NodeId(1)));
    assert!(search.reach(NodeId(1), RelationshipId(10), NodeId(0)));
    assert!(search.last_layer);
    assert!(search.advance());

    assert_eq!(search.next_end(), Some(NodeId(0)));
    assert_eq!(search.next_end(), None);
    let mut found = walks(&mut search, NodeId(0));
    found.sort();
    assert_eq!(
        found,
        [
            vec![(10, 1), (12, 2), (11, 0)],
            vec![(11, 2), (12, 1), (10, 0)],
        ]
    );
    assert!(!search.circles_next());
}

#[test]
fn a_search_for_one_circuit_keeps_two_branches_through_a_node() {
    let mut search = Shortest::default();
    search.begin(Selector::AnyShortest, NodeId(0), Circuits::Undirected);
    assert!(!search.circling());
    assert_eq!(search.next_end(), Some(NodeId(0)));
    assert_eq!(walks(&mut search, NodeId(0)), [Vec::new()]);
    assert!(search.reach(NodeId(0), RelationshipId(10), NodeId(1)));
    assert!(!search.reach(NodeId(1), RelationshipId(10), NodeId(0)));
    assert!(search.circles_next());
    search.circle();
    assert!(search.circling());
    assert!(!search.circles_next());
    assert_eq!(search.depth(), 0);
    assert_eq!(search.next_end(), None);

    assert_eq!(search.layer_node(0), Some(NodeId(0)));
    assert!(search.reach(NodeId(0), RelationshipId(10), NodeId(1)));
    assert!(search.reach(NodeId(0), RelationshipId(11), NodeId(1)));
    assert!(!search.reach(NodeId(0), RelationshipId(12), NodeId(1)));
    assert!(search.advance());
    assert_eq!(search.layer_node(0), Some(NodeId(1)));
    assert!(!search.reach(NodeId(1), RelationshipId(10), NodeId(0)));
    assert!(search.reach(NodeId(1), RelationshipId(11), NodeId(0)));
    assert_eq!(search.layer_node(1), None);
    assert!(search.advance());

    assert_eq!(search.next_end(), Some(NodeId(0)));
    assert_eq!(walks(&mut search, NodeId(0)), [vec![(10, 1), (11, 0)]]);
}
