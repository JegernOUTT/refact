//! Work-topic tests of the `workspace_organization` topic, which Buddy's organization service
//! answers. Their bodies are in `event_bus::work_topics::buddy_fixture`; they run here, where the work
//! topics live, with Buddy (refact-buddy) installed.

#[serial_test::serial(coordination_metrics, runtime_settings)]
#[tokio::test]
async fn attention_metrics_and_organization_push_mutations() {
    crate::install_for_tests();
    crate::event_bus::work_topics::buddy_fixture::attention_metrics_and_organization_push_mutations()
        .await;
}

#[tokio::test]
async fn organization_inventory_uses_one_key_and_omits_foreign_items() {
    crate::install_for_tests();
    crate::event_bus::work_topics::buddy_fixture::organization_inventory_uses_one_key_and_omits_foreign_items()
        .await;
}
