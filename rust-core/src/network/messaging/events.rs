use iroh::EndpointId;
use serde::{Deserialize, Serialize};

use crate::network::NwMessage;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum NwEvent {
    #[serde(rename_all = "camelCase")]
    MessageReceived {
        message: NwMessage,
    },
    #[serde(rename_all = "camelCase")]
    NeighborUp {
        endpoint_id: EndpointId,
    },
    #[serde(rename_all = "camelCase")]
    NeighborDown {
        endpoint_id: EndpointId,
    },
    Lagged,
}
