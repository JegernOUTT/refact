use super::Topic;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum AccessClass {
    Open,
    Chat,
    Task,
    OwnList,
    ReadOnly,
    Workspace,
    AdminOnly,
    Host,
}

impl Topic {
    pub const fn access_class(self) -> AccessClass {
        match self {
            Self::CatalogCaps
            | Self::CatalogModes
            | Self::CatalogModels
            | Self::CatalogTools
            | Self::CatalogCommands
            | Self::VoiceStatus => AccessClass::Open,
            Self::ChatThread
            | Self::ChatSettings
            | Self::ChatSubmission
            | Self::ChatPersistence
            | Self::ChatSkills
            | Self::ChatCollaboration
            | Self::JobsStatus
            | Self::PythonWorkspace => AccessClass::Chat,
            Self::TaskDetail
            | Self::TaskBoard
            | Self::TaskDocuments
            | Self::TaskMemories
            | Self::TaskGoal => AccessClass::Task,
            Self::HistoryList
            | Self::ChatActivity
            | Self::Notifications
            | Self::AgentsStatus
            | Self::TasksList => AccessClass::OwnList,
            Self::WorkspaceIndexing | Self::CodeintelStatus | Self::AppsCatalog => {
                AccessClass::ReadOnly
            }
            Self::WorkspaceRoots | Self::WorkspaceFiles | Self::WorkspaceGit => {
                AccessClass::Workspace
            }
            Self::EngineIdentity
            | Self::WorkerHealth
            | Self::CatalogHooks
            | Self::CatalogCustomization
            | Self::SettingsDefaults
            | Self::SettingsProjectDefaults
            | Self::SettingsProjectConfigs
            | Self::SettingsProjectInformation
            | Self::SettingsIndexing
            | Self::SettingsSkills
            | Self::SettingsCoordination
            | Self::SettingsBrowser
            | Self::SettingsWebSearch
            | Self::SettingsPrivacyPolicy
            | Self::SettingsPrivacyStatus
            | Self::SettingsTrajectory
            | Self::SetupStatus
            | Self::ProviderCatalog
            | Self::ProviderReadiness
            | Self::ProviderQuota
            | Self::ProviderAccount
            | Self::ProviderOauth
            | Self::DaemonIdentity
            | Self::DaemonProjects
            | Self::DaemonWorkers
            | Self::DaemonEvents
            | Self::DaemonLogs
            | Self::DaemonScheduler
            | Self::DaemonLiveChats
            | Self::McpStatus
            | Self::McpOauth
            | Self::McpInteractions
            | Self::IntegrationsCatalog
            | Self::AppsViews
            | Self::WorkOverview
            | Self::WorkCausal
            | Self::Attention
            | Self::WorkspaceWorktrees
            | Self::WorkspaceOrganization
            | Self::SchedulerAutomation
            | Self::SchedulerCron
            | Self::MetricsOverview
            | Self::ReviewStatus
            | Self::ReviewDeliveries
            | Self::BuddyState
            | Self::BuddyWork
            | Self::BuddyAttention
            | Self::BuddyDecisions
            | Self::BuddyApprovals
            | Self::BuddySupervision
            | Self::BuddyEditorial
            | Self::BuddyOperator
            | Self::ExecList
            | Self::ExecProcess
            | Self::BrowserStatus
            | Self::BrowserFrame
            | Self::VoiceTranscript
            | Self::ProviderOauthAttempt
            | Self::ProjectLogs => AccessClass::AdminOnly,
            Self::DaemonUpdate
            | Self::DaemonRuntime
            | Self::DaemonSettings
            | Self::BrowserSelection => AccessClass::Host,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::{from_value, to_value, Value};

    use super::AccessClass::{self, AdminOnly, Chat, Host, Open, OwnList, ReadOnly, Task, Workspace};
    use crate::event_bus::{ScopeKind, Topic};

    const CATALOG: [(&str, ScopeKind, AccessClass); 93] = [
        ("engine.identity", ScopeKind::Project, AdminOnly),
        ("worker.health", ScopeKind::Project, AdminOnly),
        ("workspace.roots", ScopeKind::Project, Workspace),
        ("workspace.indexing", ScopeKind::Project, ReadOnly),
        ("catalog.caps", ScopeKind::Project, Open),
        ("catalog.modes", ScopeKind::Project, Open),
        ("catalog.models", ScopeKind::Project, Open),
        ("catalog.tools", ScopeKind::Project, Open),
        ("catalog.commands", ScopeKind::Project, Open),
        ("catalog.hooks", ScopeKind::Project, AdminOnly),
        ("catalog.customization", ScopeKind::Project, AdminOnly),
        ("settings.defaults", ScopeKind::Project, AdminOnly),
        ("settings.project-defaults", ScopeKind::Project, AdminOnly),
        ("settings.project-configs", ScopeKind::Project, AdminOnly),
        (
            "settings.project-information",
            ScopeKind::Project,
            AdminOnly,
        ),
        ("settings.indexing", ScopeKind::Project, AdminOnly),
        ("settings.skills", ScopeKind::Project, AdminOnly),
        ("settings.coordination", ScopeKind::Project, AdminOnly),
        ("settings.browser", ScopeKind::Project, AdminOnly),
        ("settings.web-search", ScopeKind::Project, AdminOnly),
        ("settings.privacy-policy", ScopeKind::Project, AdminOnly),
        ("settings.privacy-status", ScopeKind::Project, AdminOnly),
        ("settings.trajectory", ScopeKind::Project, AdminOnly),
        ("setup.status", ScopeKind::Project, AdminOnly),
        ("provider.catalog", ScopeKind::Project, AdminOnly),
        ("provider.readiness", ScopeKind::Project, AdminOnly),
        ("provider.quota", ScopeKind::Project, AdminOnly),
        ("provider.account", ScopeKind::Project, AdminOnly),
        ("provider.oauth", ScopeKind::Project, AdminOnly),
        ("chat.thread", ScopeKind::Chat, Chat),
        ("chat.settings", ScopeKind::Chat, Chat),
        ("chat.submission", ScopeKind::Chat, Chat),
        ("chat.persistence", ScopeKind::Chat, Chat),
        ("chat.skills", ScopeKind::Chat, Chat),
        ("chat.collaboration", ScopeKind::Chat, Chat),
        ("history.list", ScopeKind::Project, OwnList),
        ("chat.activity", ScopeKind::Project, OwnList),
        ("notifications", ScopeKind::Project, OwnList),
        ("agents.status", ScopeKind::Project, OwnList),
        ("tasks.list", ScopeKind::Project, OwnList),
        ("task.detail", ScopeKind::Resource, Task),
        ("task.board", ScopeKind::Resource, Task),
        ("daemon.identity", ScopeKind::Daemon, AdminOnly),
        ("daemon.projects", ScopeKind::Daemon, AdminOnly),
        ("daemon.workers", ScopeKind::Daemon, AdminOnly),
        ("daemon.events", ScopeKind::Daemon, AdminOnly),
        ("daemon.logs", ScopeKind::Daemon, AdminOnly),
        ("daemon.update", ScopeKind::Daemon, Host),
        ("daemon.runtime", ScopeKind::Daemon, Host),
        ("daemon.scheduler", ScopeKind::Daemon, AdminOnly),
        ("daemon.settings", ScopeKind::Daemon, Host),
        ("daemon.live_chats", ScopeKind::Daemon, AdminOnly),
        ("mcp.status", ScopeKind::Project, AdminOnly),
        ("mcp.oauth", ScopeKind::Resource, AdminOnly),
        ("mcp.interactions", ScopeKind::Project, AdminOnly),
        ("integrations.catalog", ScopeKind::Project, AdminOnly),
        ("task.documents", ScopeKind::Resource, Task),
        ("task.memories", ScopeKind::Resource, Task),
        ("task.goal", ScopeKind::Resource, Task),
        ("jobs.status", ScopeKind::ChatResource, Chat),
        ("exec.list", ScopeKind::Project, AdminOnly),
        ("exec.process", ScopeKind::Resource, AdminOnly),
        ("python.workspace", ScopeKind::Project, Chat),
        ("apps.catalog", ScopeKind::Project, ReadOnly),
        ("apps.views", ScopeKind::Project, AdminOnly),
        ("work.overview", ScopeKind::Project, AdminOnly),
        ("work.causal", ScopeKind::Project, AdminOnly),
        ("attention", ScopeKind::Project, AdminOnly),
        ("workspace.files", ScopeKind::Project, Workspace),
        ("workspace.git", ScopeKind::Project, Workspace),
        ("workspace.worktrees", ScopeKind::Project, AdminOnly),
        ("workspace.organization", ScopeKind::Project, AdminOnly),
        ("codeintel.status", ScopeKind::Project, ReadOnly),
        ("scheduler.automation", ScopeKind::Project, AdminOnly),
        ("scheduler.cron", ScopeKind::Project, AdminOnly),
        ("metrics.overview", ScopeKind::Project, AdminOnly),
        ("review.status", ScopeKind::Resource, AdminOnly),
        ("review.deliveries", ScopeKind::Resource, AdminOnly),
        ("buddy.state", ScopeKind::Project, AdminOnly),
        ("buddy.work", ScopeKind::Project, AdminOnly),
        ("buddy.attention", ScopeKind::Project, AdminOnly),
        ("buddy.decisions", ScopeKind::Project, AdminOnly),
        ("buddy.approvals", ScopeKind::Project, AdminOnly),
        ("buddy.supervision", ScopeKind::Project, AdminOnly),
        ("buddy.editorial", ScopeKind::Project, AdminOnly),
        ("buddy.operator", ScopeKind::Project, AdminOnly),
        ("voice.status", ScopeKind::Project, Open),
        ("voice.transcript", ScopeKind::Resource, AdminOnly),
        ("browser.status", ScopeKind::Project, AdminOnly),
        ("browser.frame", ScopeKind::Resource, AdminOnly),
        ("browser.selection", ScopeKind::Resource, Host),
        ("provider.oauth-attempt", ScopeKind::Resource, AdminOnly),
        ("project.logs", ScopeKind::Project, AdminOnly),
    ];

    fn parse(name: &str) -> Topic {
        from_value(Value::from(name)).unwrap()
    }

    fn names_in(class: AccessClass) -> BTreeSet<&'static str> {
        Topic::ALL
            .iter()
            .filter(|topic| topic.access_class() == class)
            .map(|topic| topic.name())
            .collect()
    }

    #[test]
    fn catalog_is_unchanged_and_every_topic_is_classified() {
        assert_eq!(Topic::ALL.len(), CATALOG.len());
        for (topic, (name, scope, class)) in Topic::ALL.iter().copied().zip(CATALOG) {
            assert_eq!(topic.name(), name);
            assert_eq!(to_value(topic).unwrap(), Value::from(name));
            assert_eq!(parse(name), topic);
            assert_eq!(topic.scope_kind(), scope, "{name}");
            assert_eq!(topic.supports_credits(), name == "browser.frame", "{name}");
            assert_eq!(topic.access_class(), class, "{name}");
        }
    }

    #[test]
    fn own_lists_are_per_user_while_global_lists_stay_restricted() {
        assert_eq!(
            names_in(OwnList),
            BTreeSet::from([
                "agents.status",
                "chat.activity",
                "history.list",
                "notifications",
                "tasks.list",
            ])
        );
        for name in [
            "daemon.projects",
            "daemon.workers",
            "daemon.live_chats",
            "work.overview",
            "attention",
            "workspace.worktrees",
            "workspace.organization",
            "metrics.overview",
            "review.deliveries",
            "scheduler.cron",
            "mcp.interactions",
            "apps.views",
            "buddy.approvals",
            "project.logs",
            "exec.list",
        ] {
            assert_eq!(parse(name).access_class(), AdminOnly, "{name}");
        }
    }

    #[test]
    fn critical_boundaries_are_classified_on_both_sides() {
        for (inside, inside_class, outside, outside_class) in [
            ("chat.thread", Chat, "chat.activity", OwnList),
            ("chat.collaboration", Chat, "notifications", OwnList),
            ("jobs.status", Chat, "exec.process", AdminOnly),
            ("python.workspace", Chat, "exec.list", AdminOnly),
            ("task.board", Task, "tasks.list", OwnList),
            ("catalog.models", Open, "provider.catalog", AdminOnly),
            ("catalog.tools", Open, "catalog.hooks", AdminOnly),
            ("catalog.modes", Open, "catalog.customization", AdminOnly),
            ("voice.status", Open, "voice.transcript", AdminOnly),
            (
                "workspace.files",
                Workspace,
                "workspace.worktrees",
                AdminOnly,
            ),
            ("codeintel.status", ReadOnly, "metrics.overview", AdminOnly),
            ("apps.catalog", ReadOnly, "apps.views", AdminOnly),
            ("daemon.logs", AdminOnly, "daemon.update", Host),
        ] {
            assert_eq!(parse(inside).access_class(), inside_class, "{inside}");
            assert_eq!(parse(outside).access_class(), outside_class, "{outside}");
        }
    }

    #[test]
    fn open_and_host_classes_are_exact() {
        assert_eq!(
            names_in(Open),
            BTreeSet::from([
                "catalog.caps",
                "catalog.commands",
                "catalog.models",
                "catalog.modes",
                "catalog.tools",
                "voice.status",
            ])
        );
        assert_eq!(
            names_in(Host),
            BTreeSet::from([
                "browser.selection",
                "daemon.runtime",
                "daemon.settings",
                "daemon.update",
            ])
        );
    }
}
