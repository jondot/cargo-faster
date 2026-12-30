#[test]
fn dropped() {
    drop(base::Guard);
    assert_eq!(base::DROPS.load(std::sync::atomic::Ordering::SeqCst), 1);
}
