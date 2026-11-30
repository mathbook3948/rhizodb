use super::GraphError;
use super::advanced;

#[test]
fn a_step_that_moves_past_its_cursor_keeps_its_next_cursor() {
    assert_eq!(advanced(None, Some(vec![1])).unwrap(), Some(vec![1]));
    assert_eq!(
        advanced(Some(&[1]), Some(vec![1, 0])).unwrap(),
        Some(vec![1, 0])
    );
    assert_eq!(advanced(Some(&[1]), None).unwrap(), None);
}

#[test]
fn a_step_that_stops_at_or_before_its_cursor_is_corruption() {
    for next in [vec![1, 2], vec![1], vec![0, 9]] {
        assert!(
            matches!(
                advanced(Some(&[1, 2]), Some(next.clone())),
                Err(GraphError::Corrupt(_))
            ),
            "{next:?}"
        );
    }
}
