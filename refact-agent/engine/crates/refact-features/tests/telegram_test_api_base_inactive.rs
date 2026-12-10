//! With `test-support` compiled in (core's and the integrations runtime's) but test mode never
//! switched on, the Telegram notifier behaves as in production: the test API base set on a context
//! is ignored and `api_base_for_test` is not a configuration key. This binary never calls
//! `refact_lsp::test_mode::activate()` and builds no test context (which would).

use refact_integrations_rt::integrations::integr_abstract::IntegrationTrait;
use refact_integrations_rt::integrations::notifier::integr_notifier_telegram::{
    set_test_api_base, test_api_base, IntegrationNotifierTelegram,
};
use refact_lsp::global_context::{create_global_context, CommandLine};
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn without_activation_the_test_api_base_is_ignored_and_not_a_config_key() {
    // An engine like the binary's at this layer, and no test mode.
    refact_integrations_rt::install();
    refact_agents_rt::install();
    refact_features::install();
    let work = tempfile::tempdir().unwrap();
    let cmdline =
        CommandLine::from_iter_safe(["notifier-test-api-base-inactive", "--no-scheduler"]).unwrap();
    let (gcx, _shutdown) = create_global_context(
        work.path().join("cache"),
        work.path().join("config"),
        cmdline,
    )
    .await
    .unwrap();
    assert!(!refact_lsp::test_mode::active());

    set_test_api_base(&gcx, "http://127.0.0.1:9");
    assert_eq!(test_api_base(&gcx), None);

    let mut integration = IntegrationNotifierTelegram::default();
    integration
        .integr_settings_apply(
            gcx.clone(),
            String::new(),
            &json!({"bot_token": "t", "default_chat_id": "c", "api_base_for_test": 42}),
        )
        .await
        .unwrap();
    assert_eq!(
        integration.integr_settings_as_json(),
        json!({"bot_token": "t", "default_chat_id": "c"})
    );
    assert!(!refact_lsp::test_mode::active());
}
