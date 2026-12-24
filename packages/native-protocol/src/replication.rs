// SPDX-License-Identifier: Apache-2.0
//! The grant of a standby to stream one storage generation from its primary (authoritative
//! TypeScript contract: `signReplicationGrant` in packages/contracts/src/route-token-core.ts). The
//! API signs it with the key of the primary's node, so only that node's gateway takes it. It is no
//! route: it names no role a client may use and admits to nothing but the replication stream. The
//! gateway also compares `op` and `sg` with the agent's table, which ends a grant before its time.
use crate::{
    constant,
    route::decode,
    valid_pattern,
    wake::{MAX_SAFE, kid, positive},
    wire,
};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub v: u8,
    pub db: String,
    pub rg: String,
    pub kid: String,
    pub iat: u64,
    pub exp: u64,
    pub node: String,
    pub gw: String,
    pub standby: String,
    pub op: String,
    pub sg: u64,
}
impl Grant {
    fn valid(&self) -> bool {
        self.v == 1
            && valid_pattern("database", &self.db)
            && valid_pattern("region", &self.rg)
            && kid(&self.kid)
            && self.iat <= MAX_SAFE
            && self.exp <= MAX_SAFE
            && valid_pattern("node", &self.node)
            && self.gw.starts_with("https://")
            && valid_pattern("node", &self.standby)
            && self.standby != self.node
            && valid_pattern("operation", &self.op)
            && positive(self.sg)
    }
}

/// Verifies a grant with the gateway's node keys; `node` is the node this gateway serves.
pub fn verify(
    token: Option<&str>,
    keys: &HashMap<String, Vec<u8>>,
    region: &str,
    node: &str,
    now_ms: u64,
) -> Result<Grant, &'static str> {
    let token = token.filter(|v| !v.is_empty()).ok_or("missing")?;
    if token.len() > constant("REPLICATION_GRANT_MAX_LENGTH") as usize {
        return Err("too_long");
    }
    let parts: Vec<_> = token.split('.').collect();
    if parts.len() != 3 || parts[0] != wire("replicationGrantPrefix") {
        return Err("malformed");
    }
    let payload = decode(parts[1]).ok_or("malformed")?;
    let signature = decode(parts[2])
        .filter(|v| v.len() == constant("ROUTE_TOKEN_SIGNATURE_BYTES") as usize)
        .ok_or("malformed")?;
    let value: serde_json::Value = serde_json::from_slice(&payload).map_err(|_| "malformed")?;
    let key = value["kid"]
        .as_str()
        .and_then(|kid| keys.get(kid))
        .filter(|v| v.len() >= constant("ROUTE_KEY_MIN_BYTES") as usize)
        .ok_or("unknown_kid")?;
    let mut mac = Hmac::<Sha256>::new_from_slice(key).map_err(|_| "unknown_kid")?;
    mac.update(wire("replicationGrantSignatureDomain").as_bytes());
    mac.update(parts[1].as_bytes());
    mac.verify_slice(&signature).map_err(|_| "bad_signature")?;
    let grant: Grant = serde_json::from_value(value).map_err(|_| "invalid_claims")?;
    if !grant.valid() {
        return Err("invalid_claims");
    }
    if grant.rg != region {
        return Err("wrong_region");
    }
    if grant.node != node {
        return Err("wrong_node");
    }
    let now = now_ms / 1000;
    if grant.exp <= grant.iat
        || grant.exp - grant.iat > constant("REPLICATION_GRANT_LIFETIME_SECONDS")
    {
        return Err("invalid_lifetime");
    }
    if grant.iat > now + constant("ROUTE_TOKEN_SKEW_SECONDS") {
        return Err("not_yet_valid");
    }
    if now >= grant.exp {
        return Err("expired");
    }
    Ok(grant)
}
