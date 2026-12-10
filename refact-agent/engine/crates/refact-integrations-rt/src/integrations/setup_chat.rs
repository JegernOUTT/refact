use std::sync::Arc;

use crate::global_context::GlobalContext;
use crate::integrations::setting_up_integrations::integrations_all;

pub(crate) async fn expand_setup_prompt(gcx: Arc<GlobalContext>, mut sp_text: String) -> String {
    if sp_text.contains("%ALL_INTEGRATIONS%") {
        let allow_experimental = gcx.cmdline.experimental;
        let all_integrations = crate::integrations::integrations_list(allow_experimental);
        sp_text = sp_text.replace("%ALL_INTEGRATIONS%", &all_integrations.join(", "));
    }

    if sp_text.contains("%AVAILABLE_INTEGRATIONS%") {
        let integrations_all = integrations_all(gcx.clone(), false).await.integrations;
        let integrations = integrations_all
            .iter()
            .filter(|x| x.integr_config_exists && x.project_path.is_empty())
            .collect::<Vec<_>>();
        sp_text = sp_text.replace(
            "%AVAILABLE_INTEGRATIONS%",
            &integrations
                .iter()
                .map(|x| x.integr_name.clone())
                .collect::<Vec<_>>()
                .join(", "),
        );
    }

    sp_text
}
