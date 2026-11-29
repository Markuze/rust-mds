//! UR-002 probe: `calc_new_max_size` must be total for every client size.
//! The sizes come unchecked from SETATTR and MClientCaps. The test profile
//! inherits `[profile.dev]`, which keeps overflow checks, as the serving
//! debug binary does.
use super::*;
use std::panic::catch_unwind;

/// `EngineConfig::default().writeable_range_max_inc_objs`.
const INC: u64 = 1024;

fn text(p: Box<dyn std::any::Any + Send>) -> String {
    p.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_default()
}

#[test]
fn ur002_max_size_of_i64_max_is_not_zero() {
    let l = FileLayout::default_for_pool(1);
    // 2^63-1: the kernel MAX_LFS_FILESIZE. `(size + 1) << 1` drops the bit.
    let size = i64::MAX as u64;
    let m = calc_new_max_size(&l, size, INC);
    println!("UR-002 calc_new_max_size(default layout, 2^63-1, 1024) = {m}");
    assert_ne!(m, 0, "a writer range for size 2^63-1 must not be 0");
}

#[test]
fn ur002_max_size_of_u64_max_does_not_panic() {
    let r = catch_unwind(|| calc_new_max_size(&FileLayout::default_for_pool(1), u64::MAX, INC));
    println!("UR-002 calc_new_max_size(u64::MAX) -> {:?}", r.as_ref().ok());
    assert!(
        r.is_ok(),
        "calc_new_max_size(u64::MAX) panicked: {}",
        text(r.unwrap_err())
    );
}

#[test]
fn ur002_max_size_of_u64_max_minus_one_does_not_panic() {
    let r = catch_unwind(|| {
        calc_new_max_size(&FileLayout::default_for_pool(1), u64::MAX - 1, INC)
    });
    println!("UR-002 calc_new_max_size(u64::MAX - 1) -> {:?}", r.as_ref().ok());
    assert!(
        r.is_ok(),
        "calc_new_max_size(u64::MAX - 1) panicked: {}",
        text(r.unwrap_err())
    );
}
