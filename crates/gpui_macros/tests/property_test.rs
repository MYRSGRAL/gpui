use gpui::TestAppContext;

#[gpui::property_test]
fn sync_test_can_mutate_its_arguments(mut values: Vec<u8>, _cx: &mut TestAppContext) {
    values.push(0);
    values.sort_unstable();
    assert_eq!(values.first(), Some(&0));
}

#[gpui::property_test]
async fn async_test_can_mutate_its_arguments(mut values: Vec<u8>, _cx: &mut TestAppContext) {
    values.push(0);
    values.sort_unstable();
    assert_eq!(values.first(), Some(&0));
}
