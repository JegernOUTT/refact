//! Access metadata for provider-management route templates relative to `/v1`, not an authorization layer.
//! A missing classification is not permission to access a route. Other route families are not listed here.

pub mod role_policy;

use crate::event_bus::topic_access::AccessClass;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum RouteMethod {
    Get,
    Head,
    Post,
    Put,
    Patch,
    Delete,
    Options,
    Trace,
}

pub const PROVIDER_MANAGEMENT_ROUTES: [(RouteMethod, &str); 29] = [
    (RouteMethod::Get, "/providers"),
    (RouteMethod::Get, "/providers/quotas"),
    (RouteMethod::Get, "/providers/:name"),
    (RouteMethod::Post, "/providers/:name"),
    (RouteMethod::Delete, "/providers/:name"),
    (RouteMethod::Get, "/providers/:name/bedrock/profiles"),
    (RouteMethod::Post, "/providers/:name/bedrock/verify"),
    (RouteMethod::Post, "/providers/:name/bedrock/probe"),
    (RouteMethod::Post, "/providers/:name/bedrock/apply"),
    (RouteMethod::Get, "/providers/:name/schema"),
    (RouteMethod::Get, "/providers/:name/available-models"),
    (
        RouteMethod::Get,
        "/providers/:name/models/:model_id/endpoints",
    ),
    (RouteMethod::Post, "/providers/:name/models/toggle"),
    (RouteMethod::Post, "/providers/:name/models/provider"),
    (RouteMethod::Post, "/providers/:name/custom-models"),
    (RouteMethod::Delete, "/providers/:name/custom-models"),
    (RouteMethod::Post, "/providers/:name/custom-models/remove"),
    (RouteMethod::Get, "/providers/:name/account-info"),
    (RouteMethod::Get, "/providers/:name/health"),
    (RouteMethod::Get, "/providers/:name/litellm/account"),
    (RouteMethod::Get, "/providers/:name/litellm/usage"),
    (RouteMethod::Post, "/providers/:name/usage/redeem"),
    (RouteMethod::Get, "/providers/:name/usage/resets"),
    (RouteMethod::Post, "/providers/:name/oauth/start"),
    (RouteMethod::Post, "/providers/:name/oauth/exchange"),
    (RouteMethod::Post, "/providers/:name/oauth/logout"),
    (RouteMethod::Get, "/providers/:name/oauth/callback"),
    (RouteMethod::Post, "/defaults"),
    (RouteMethod::Post, "/project-defaults"),
];

/// Axum also serves HEAD for a GET registration. These pairs are not explicit registrations.
pub const IMPLICIT_METHODS: [(RouteMethod, RouteMethod); 1] =
    [(RouteMethod::Head, RouteMethod::Get)];

pub fn route_access_class(method: RouteMethod, template: &str) -> Option<AccessClass> {
    let declared = |method: RouteMethod| {
        PROVIDER_MANAGEMENT_ROUTES
            .iter()
            .any(|&(declared_method, declared_template)| {
                declared_method == method && declared_template == template
            })
    };
    let implicit = IMPLICIT_METHODS
        .iter()
        .any(|&(implicit_method, served_by)| implicit_method == method && declared(served_by));
    (declared(method) || implicit).then_some(AccessClass::AdminOnly)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::RouteMethod::{self, Delete, Get, Head, Options, Patch, Post, Put, Trace};
    use super::{route_access_class, IMPLICIT_METHODS, PROVIDER_MANAGEMENT_ROUTES};
    use crate::event_bus::topic_access::AccessClass::{AdminOnly, Open};
    use crate::event_bus::Topic;

    const METHODS: [RouteMethod; 8] = [Get, Head, Post, Put, Patch, Delete, Options, Trace];

    const EXPECTED: [(RouteMethod, &str); 29] = [
        (Get, "/providers"),
        (Get, "/providers/quotas"),
        (Get, "/providers/:name"),
        (Post, "/providers/:name"),
        (Delete, "/providers/:name"),
        (Get, "/providers/:name/bedrock/profiles"),
        (Post, "/providers/:name/bedrock/verify"),
        (Post, "/providers/:name/bedrock/probe"),
        (Post, "/providers/:name/bedrock/apply"),
        (Get, "/providers/:name/schema"),
        (Get, "/providers/:name/available-models"),
        (Get, "/providers/:name/models/:model_id/endpoints"),
        (Post, "/providers/:name/models/toggle"),
        (Post, "/providers/:name/models/provider"),
        (Post, "/providers/:name/custom-models"),
        (Delete, "/providers/:name/custom-models"),
        (Post, "/providers/:name/custom-models/remove"),
        (Get, "/providers/:name/account-info"),
        (Get, "/providers/:name/health"),
        (Get, "/providers/:name/litellm/account"),
        (Get, "/providers/:name/litellm/usage"),
        (Post, "/providers/:name/usage/redeem"),
        (Get, "/providers/:name/usage/resets"),
        (Post, "/providers/:name/oauth/start"),
        (Post, "/providers/:name/oauth/exchange"),
        (Post, "/providers/:name/oauth/logout"),
        (Get, "/providers/:name/oauth/callback"),
        (Post, "/defaults"),
        (Post, "/project-defaults"),
    ];

    const GET_TEMPLATES: [&str; 13] = [
        "/providers",
        "/providers/quotas",
        "/providers/:name",
        "/providers/:name/bedrock/profiles",
        "/providers/:name/schema",
        "/providers/:name/available-models",
        "/providers/:name/models/:model_id/endpoints",
        "/providers/:name/account-info",
        "/providers/:name/health",
        "/providers/:name/litellm/account",
        "/providers/:name/litellm/usage",
        "/providers/:name/usage/resets",
        "/providers/:name/oauth/callback",
    ];

    const NON_GET_TEMPLATES: [&str; 13] = [
        "/providers/:name/bedrock/verify",
        "/providers/:name/bedrock/probe",
        "/providers/:name/bedrock/apply",
        "/providers/:name/models/toggle",
        "/providers/:name/models/provider",
        "/providers/:name/custom-models",
        "/providers/:name/custom-models/remove",
        "/providers/:name/usage/redeem",
        "/providers/:name/oauth/start",
        "/providers/:name/oauth/exchange",
        "/providers/:name/oauth/logout",
        "/defaults",
        "/project-defaults",
    ];

    fn expected_declared(method: RouteMethod, template: &str) -> bool {
        EXPECTED.iter().any(|&(m, t)| m == method && t == template)
    }

    fn assert_unclassified_for_every_method(template: &str) {
        for method in METHODS {
            assert_eq!(
                route_access_class(method, template),
                None,
                "{method:?} {template:?}"
            );
        }
    }

    #[test]
    fn declared_manifest_matches_expected_provider_method_templates() {
        assert_eq!(PROVIDER_MANAGEMENT_ROUTES, EXPECTED);
        let distinct: HashSet<_> = PROVIDER_MANAGEMENT_ROUTES.iter().collect();
        assert_eq!(distinct.len(), 29);
        let count = |method| EXPECTED.iter().filter(|&&(m, _)| m == method).count();
        assert_eq!((count(Get), count(Post), count(Delete)), (13, 14, 2));
        for (method, template) in EXPECTED {
            assert_eq!(
                route_access_class(method, template),
                Some(AdminOnly),
                "{method:?} {template}"
            );
        }
    }

    #[test]
    fn head_is_classified_only_where_get_is_registered() {
        assert_eq!(IMPLICIT_METHODS, [(Head, Get)]);
        assert!(!EXPECTED.iter().any(|&(m, _)| m == Head));
        let templates: HashSet<&str> = EXPECTED.iter().map(|&(_, t)| t).collect();
        let listed: HashSet<&str> = GET_TEMPLATES.into_iter().chain(NON_GET_TEMPLATES).collect();
        assert_eq!(templates, listed);
        for template in GET_TEMPLATES {
            assert_eq!(
                route_access_class(Get, template),
                Some(AdminOnly),
                "{template}"
            );
            assert_eq!(
                route_access_class(Head, template),
                Some(AdminOnly),
                "{template}"
            );
        }
        for template in NON_GET_TEMPLATES {
            assert_eq!(route_access_class(Get, template), None, "{template}");
            assert_eq!(route_access_class(Head, template), None, "{template}");
        }
    }

    #[test]
    fn methods_outside_the_registration_are_unclassified() {
        for (method, template) in [
            (Get, "/defaults"),
            (Head, "/defaults"),
            (Put, "/defaults"),
            (Get, "/project-defaults"),
            (Delete, "/project-defaults"),
            (Post, "/providers"),
            (Delete, "/providers"),
            (Post, "/providers/quotas"),
            (Delete, "/providers/quotas"),
            (Put, "/providers/:name"),
            (Patch, "/providers/:name"),
            (Options, "/providers/:name"),
            (Trace, "/providers/:name"),
            (Get, "/providers/:name/custom-models"),
            (Patch, "/providers/:name/custom-models"),
            (Delete, "/providers/:name/custom-models/remove"),
            (Get, "/providers/:name/oauth/start"),
            (Post, "/providers/:name/oauth/callback"),
            (Options, "/providers"),
        ] {
            assert_eq!(
                route_access_class(method, template),
                None,
                "{method:?} {template}"
            );
        }
        for &(_, template) in &EXPECTED {
            for method in METHODS {
                let expected = expected_declared(method, template)
                    || (method == Head && expected_declared(Get, template));
                assert_eq!(
                    route_access_class(method, template),
                    expected.then_some(AdminOnly),
                    "{method:?} {template}"
                );
            }
        }
    }

    #[test]
    fn neighboring_and_similarly_named_routes_are_unclassified() {
        for template in [
            "/providers/quotas/refresh",
            "/providers/:name/litellm/mcp",
            "/providers/:name/litellm/mcp/rescan",
            "/providers/:name/litellm/mcp/:server_id/enable",
            "/providers/:name/litellm/mcp/:server_id/disable",
            "/providers/:name/models",
            "/providers/:name/usage",
            "/providers/:name/quota",
            "/catalog/caps/refresh",
            "/caps",
            "/models",
            "/model-capabilities",
            "/model-supported",
            "/v1/models",
            "/openrouter/health",
            "/openrouter/account-info",
            "/google-gemini/health",
            "/mcp/oauth/start",
            "/mcp/oauth/exchange",
            "/mcp/oauth/logout",
            "/mcp/oauth/callback",
            "/buddy/drafts/defaults",
            "/settings/defaults",
            "/project-configs",
            "/provider",
            "/providers-list",
            "/defaults-update",
        ] {
            assert_unclassified_for_every_method(template);
        }
    }

    #[test]
    fn concrete_and_malformed_inputs_are_unclassified() {
        for template in [
            "",
            "/",
            "*",
            "/*",
            "providers",
            "providers/:name",
            "/v1/providers",
            "/v1/providers/:name",
            "/v1/defaults",
            "/providers/",
            "/providers/:name/",
            "/defaults/",
            "/project-defaults/",
            "//providers",
            "/providers//schema",
            "/Providers",
            "/PROVIDERS",
            "/Defaults",
            " /providers",
            "/providers ",
            "/providers\n",
            "/providers?x=1",
            "/providers#top",
            "/providers/openai",
            "/providers/openai/schema",
            "/providers/:name/models/gpt-4/endpoints",
            "/providers/openai/oauth/callback?code=x",
            "/providers/:NAME",
            "/providers/:id",
            "/providers/:name/models/:id/endpoints",
            "/providers/{name}",
            "/providers/*name",
            "/providers/%3Aname",
            "/providers/:name/../defaults",
            "/providers/./quotas",
            "/providers/:name/bedrock",
            "/providers/:name/oauth",
            "/providers/:name/litellm",
            "/providers/:name/custom-models/remove/extra",
            "/providers/quotas/",
            "/project-defaults/:name",
        ] {
            assert_unclassified_for_every_method(template);
        }
    }

    #[test]
    fn topic_classes_are_preserved() {
        for topic in [
            Topic::ProviderCatalog,
            Topic::ProviderReadiness,
            Topic::ProviderQuota,
            Topic::ProviderAccount,
            Topic::ProviderOauth,
            Topic::ProviderOauthAttempt,
            Topic::SettingsDefaults,
            Topic::SettingsProjectDefaults,
        ] {
            assert_eq!(topic.access_class(), AdminOnly, "{topic:?}");
        }
        for topic in [Topic::CatalogModels, Topic::CatalogCaps] {
            assert_eq!(topic.access_class(), Open, "{topic:?}");
        }
    }
}
