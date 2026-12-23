//! Concrete cases; the `ensures` clauses are proved for all inputs.
use crate::{
    retry::{delay, expires_within},
    tunnel_ref::{parse, Parsed},
};

#[test]
fn delays_double_up_to_the_cap() {
    let waits: Vec<u64> = (0..6).map(|failures| delay(1, 10, failures)).collect();
    assert_eq!(waits, [1, 2, 4, 8, 10, 10]);
    assert_eq!(delay(1, u64::MAX, 63), 1 << 63);
    assert_eq!(delay(1, u64::MAX, u32::MAX), u64::MAX);
    assert_eq!(delay(0, 10, u32::MAX), 0);
    assert_eq!(delay(20, 10, 0), 10);
}

#[test]
fn expiry_edges() {
    assert!(expires_within(Some(1000), 900, 100));
    assert!(!expires_within(Some(1001), 900, 100));
    assert!(expires_within(Some(u64::MAX), 1, u64::MAX));
    assert!(!expires_within(None, u64::MAX, 0));
}

#[test]
fn references_split_at_the_dot() {
    assert_eq!(parse(b"box-coc"), Parsed::Id);
    assert_eq!(parse(b"box-coc.usw2"), Parsed::IdAndCluster(7));
    assert_eq!(parse(b"-box.usw2"), Parsed::BadId(4));
    assert_eq!(parse(b"box."), Parsed::BadCluster(3));
    assert_eq!(parse(b"box.a.b"), Parsed::BadCluster(3));
}
