pub mod builtin;
pub mod destination;
pub mod gate;
pub mod matching;
pub mod policy;
pub mod record;
#[cfg(feature = "test-util")]
pub mod testing;

pub use destination::{Destination, DestinationId, DestinationKind};
pub use gate::{clear, records_from_messages, Cleared, PrivacyAuditError, PrivacyAudited, Refusal};
pub use matching::{compile_patterns, ClassificationBatch, CompiledPolicy, PolicyError};
pub use policy::{
    load_policy, merge_project, migrate_legacy, parse_policy_yaml, LegacyPrivacyPolicy, PolicyLoad,
    PrivacyPolicy, ProviderToolAccess, ShellBehavior, SubagentPolicy, ToolAccess, Zone,
};
pub use record::{Attribution, FileRecord, PrivacyRecord};

use refact_core::privacy_types::{FilePrivacyLevel, PrivacySettings};
use std::path::Path;

fn legacy_patterns(patterns: &[String]) -> Vec<String> {
    let mut expanded = Vec::with_capacity(patterns.len() * 2);
    for pattern in patterns {
        expanded.push(pattern.clone());
        if !pattern
            .chars()
            .any(|character| matches!(character, '*' | '?' | '[' | ']'))
        {
            expanded.push(format!("*{pattern}"));
        }
    }
    expanded
}

pub fn legacy_path_policy(privacy_settings: &PrivacySettings) -> PrivacyPolicy {
    let mut policy = crate::migrate_legacy(crate::LegacyPrivacyPolicy {
        blocked: legacy_patterns(&privacy_settings.privacy_rules.blocked),
        only_send_to_servers_i_control: legacy_patterns(
            &privacy_settings
                .privacy_rules
                .only_send_to_servers_I_control,
        ),
    });
    if let Some(zone) = policy
        .zones
        .iter_mut()
        .find(|zone| zone.name == "only_send_to_servers_i_control")
    {
        zone.send_to.push("legacy_controlled_server".to_string());
    }
    policy
}

pub fn allows_native_file_write(policy: &CompiledPolicy, path: &Path) -> bool {
    file_privacy_level_with_policy(policy, path) == FilePrivacyLevel::AllowToSendAnywhere
}

pub fn file_privacy_level_with_policy(
    policy: &crate::CompiledPolicy,
    path: &Path,
) -> FilePrivacyLevel {
    let zone = policy.zone_for_path(path);
    if zone.name == "blocked" {
        FilePrivacyLevel::Blocked
    } else if zone.send_to.len() == 1 && zone.send_to[0] == "*" {
        FilePrivacyLevel::AllowToSendAnywhere
    } else if !zone.send_to.is_empty() {
        FilePrivacyLevel::OnlySendToServersIControl
    } else {
        FilePrivacyLevel::Blocked
    }
}
