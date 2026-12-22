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
    search.begin(Selector::AllShortest, NodeId(0));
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
    search.begin(Selector::AnyShortest, NodeId(0));
    search.reach(NodeId(0), RelationshipId(1), NodeId(1));
    search.advance();
    search.begin(Selector::AnyShortest, NodeId(1));
    assert_eq!(search.next_end(), Some(NodeId(1)));
    assert_eq!(search.next_end(), None);
    assert!(search.reach(NodeId(1), RelationshipId(1), NodeId(0)));
    assert!(search.advance());
    assert_eq!(walks(&mut search, NodeId(0)), [vec![(1, 0)]]);
}

#[test]
fn any_shortest_keeps_only_the_first_way_to_a_node() {
    let mut search = Shortest::default();
    search.begin(Selector::AnyShortest, NodeId(0));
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
    search.begin(Selector::AllShortest, NodeId(0));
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
    search.begin(Selector::AnyShortest, NodeId(0));
    assert!(!search.confined());
    assert_eq!(search.goal, None);
}
