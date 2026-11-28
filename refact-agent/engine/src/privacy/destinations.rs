use refact_privacy::{Destination, DestinationId, DestinationKind};


pub(crate) fn mcp_destination(server_name: &str) -> Destination {
    Destination {
        id: DestinationId(server_name.to_owned()),
        kind: DestinationKind::Mcp,
        display_name: server_name.to_owned(),
    }
}
