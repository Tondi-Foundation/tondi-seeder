//! Discovery advertises endpoints; it grants neither membership nor checkpoint trust.
use anyhow::{Result, bail, ensure};
use hickory_proto::{
    op::{Message, MessageType, OpCode, ResponseCode},
    rr::{
        Name, RData, Record, RecordType,
        rdata::{A, AAAA, SRV, TXT},
    },
};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Manifest {
    pub chain: String,
    pub protocol: String,
    pub genesis: String,
    pub network: String,
    pub rpc_url: String,
    pub address_prefix: String,
}
impl Manifest {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.chain == "testnet"
                && self.protocol == "tondi-native"
                && self.address_prefix == "tonditest",
            "current Tondi Testnet required"
        );
        for hash in [&self.genesis, &self.network] {
            ensure!(
                hash.len() == 64
                    && hash
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    && hash.bytes().any(|b| b != b'0'),
                "canonical network identity"
            );
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Peer {
    pub rpc_url: String,
    pub head: String,
    pub certified_through: String,
    pub observed_at: u64,
    #[serde(skip)]
    pub advanced_at: u64,
}

/// Progress history outlives a failed probe or removal from published answers.
/// Otherwise a stopped node is treated as new and advertised again next poll.
#[derive(Default)]
pub struct PeerObservations(std::collections::BTreeMap<String, Peer>);
impl PeerObservations {
    pub fn observe(
        &mut self,
        manifest: &Manifest,
        rpc: &str,
        status: &serde_json::Value,
        now: u64,
    ) -> Result<Peer> {
        let peer = checked_peer(manifest, rpc, status, self.0.get(rpc), now)?;
        self.0.insert(rpc.to_owned(), peer.clone());
        Ok(peer)
    }
    pub fn retain(&mut self, candidates: &[String]) {
        self.0.retain(|rpc, _| candidates.contains(rpc));
    }
}
pub fn endpoint(text: &str, allow_private: bool) -> Result<(reqwest::Url, SocketAddr)> {
    let url = reqwest::Url::parse(text)?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && matches!(url.path(), "" | "/"),
        "numeric RPC base URL required"
    );
    let ip: IpAddr = url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("RPC host"))?
        .trim_matches(['[', ']'])
        .parse()?;
    ensure!(
        !ip.is_unspecified() && !ip.is_multicast(),
        "routable RPC address required"
    );
    let private = match ip {
        IpAddr::V4(ip) => {
            ensure!(
                !ip.is_link_local() && !ip.is_broadcast(),
                "link-local/broadcast RPC forbidden"
            );
            ip.is_private() || ip.is_loopback()
        }
        IpAddr::V6(ip) => {
            ensure!(!ip.is_unicast_link_local(), "link-local RPC forbidden");
            ip.is_unique_local() || ip.is_loopback()
        }
    };
    ensure!(
        allow_private || !private,
        "private RPC requires --allow-private"
    );
    let port = url
        .port_or_known_default()
        .ok_or_else(|| anyhow::anyhow!("RPC port"))?;
    Ok((url, SocketAddr::new(ip, port)))
}
pub fn checked_peer(
    manifest: &Manifest,
    rpc: &str,
    status: &serde_json::Value,
    old: Option<&Peer>,
    now: u64,
) -> Result<Peer> {
    ensure!(
        status["chain"] == manifest.chain
            && status["protocol"] == manifest.protocol
            && status["genesis"] == manifest.genesis
            && status["network"] == manifest.network
            && status["chainTrusted"] == true,
        "incompatible or untrusted node"
    );
    let certified = status["certifiedThrough"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("certification quantity"))?;
    let n = certified.parse::<u64>()?;
    ensure!(n > 0 && n.to_string() == certified, "no certified progress");
    let head = status["head"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("head"))?;
    ensure!(
        head.len() == 64
            && head
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "head representation"
    );
    let advanced_at = if let Some(old) = old {
        let before = old.certified_through.parse::<u64>()?;
        ensure!(n >= before, "certified prefix regressed");
        if n > before { now } else { old.advanced_at }
    } else {
        now
    };
    ensure!(
        now.saturating_sub(advanced_at) <= 60,
        "certified progress stalled"
    );
    Ok(Peer {
        rpc_url: rpc.trim_end_matches('/').into(),
        head: head.into(),
        certified_through: certified.into(),
        observed_at: now,
        advanced_at,
    })
}
pub fn response(
    packet: &[u8],
    zone: &Name,
    manifest: &Manifest,
    peers: &[Peer],
    now: u64,
    udp: bool,
) -> Result<Vec<u8>> {
    let query = Message::from_vec(packet)?;
    ensure!(
        query.message_type() == MessageType::Query
            && query.op_code() == OpCode::Query
            && query.queries().len() == 1,
        "one ordinary question required"
    );
    let q = &query.queries()[0];
    let mut out = Message::new();
    out.set_id(query.id())
        .set_message_type(MessageType::Response)
        .set_op_code(OpCode::Query)
        .set_authoritative(true)
        .set_recursion_desired(query.recursion_desired())
        .set_recursion_available(false)
        .add_query(q.clone());
    let service = Name::from_ascii(format!("_tondi-rpc._tcp.{}", zone.to_ascii()))?;
    let live = peers
        .iter()
        .filter(|p| {
            now.saturating_sub(p.observed_at) <= 30 && now.saturating_sub(p.advanced_at) <= 60
        })
        .take(8)
        .collect::<Vec<_>>();
    let mut known = q.name() == zone || q.name() == &service;
    if q.name() == zone && q.query_type() == RecordType::TXT {
        let value = format!(
            "tondi-native genesis={} network={}",
            manifest.genesis, manifest.network
        );
        out.add_answer(Record::from_rdata(
            zone.clone(),
            30,
            RData::TXT(TXT::new(vec![value])),
        ));
    }
    for (index, peer) in live.iter().enumerate() {
        let (_, socket) = endpoint(&peer.rpc_url, true)?;
        let name = Name::from_ascii(format!("rpc{index}.{}", zone.to_ascii()))?;
        if q.name() == &name {
            known = true;
        }
        let data = match socket.ip() {
            IpAddr::V4(ip) => RData::A(A(ip)),
            IpAddr::V6(ip) => RData::AAAA(AAAA(ip)),
        };
        if q.name() == &service && q.query_type() == RecordType::SRV {
            // HTTPS must be supplied as an explicit peer URL; SRV's profile is HTTP.
            if !peer.rpc_url.starts_with("http://") {
                continue;
            }
            out.add_answer(Record::from_rdata(
                service.clone(),
                30,
                RData::SRV(SRV::new(0, 1, socket.port(), name.clone())),
            ));
            out.add_additional(Record::from_rdata(name, 30, data));
        } else if (q.name() == zone || q.name() == &name) && q.query_type() == data.record_type() {
            out.add_answer(Record::from_rdata(q.name().clone(), 30, data));
        }
    }
    if !known {
        out.set_response_code(ResponseCode::NXDomain);
    }
    let bytes = out.to_vec()?;
    if udp && bytes.len() > 1232 {
        out.answers_mut().clear();
        out.additionals_mut().clear();
        out.set_truncated(true);
        return Ok(out.to_vec()?);
    }
    if bytes.len() > 4096 {
        bail!("bounded DNS response");
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn manifest() -> Manifest {
        Manifest {
            chain: "testnet".into(),
            protocol: "tondi-native".into(),
            genesis: "01".repeat(32),
            network: "02".repeat(32),
            rpc_url: "http://127.0.0.1:19200".into(),
            address_prefix: "tonditest".into(),
        }
    }
    #[test]
    fn identities_progress_and_expiry_are_required() {
        let m = manifest();
        m.validate().unwrap();
        let mut s = serde_json::json!({"chain":m.chain,"protocol":m.protocol,"genesis":m.genesis,"network":m.network,"chainTrusted":true,"certifiedThrough":"1","head":"03".repeat(32)});
        let p = checked_peer(&m, &m.rpc_url, &s, None, 10).unwrap();
        assert!(checked_peer(&m, &m.rpc_url, &s, Some(&p), 71).is_err());
        s["certifiedThrough"] = "2".into();
        assert!(checked_peer(&m, &m.rpc_url, &s, Some(&p), 71).is_ok());
        s["genesis"] = "04".repeat(32).into();
        assert!(checked_peer(&m, &m.rpc_url, &s, None, 10).is_err());
    }
    #[test]
    fn an_unpublished_stalled_peer_cannot_reset_its_progress_window() {
        let m = manifest();
        let mut history = PeerObservations::default();
        let mut status = serde_json::json!({"chain":m.chain,"protocol":m.protocol,"genesis":m.genesis,"network":m.network,"chainTrusted":true,"certifiedThrough":"1","head":"03".repeat(32)});
        history.observe(&m, &m.rpc_url, &status, 10).unwrap();
        // Failed probes leave no published Peer; they must not erase progress history.
        assert!(history.observe(&m, &m.rpc_url, &status, 71).is_err());
        assert!(history.observe(&m, &m.rpc_url, &status, 76).is_err());
        assert!(history.observe(&m, &m.rpc_url, &status, 136).is_err());
        status["certifiedThrough"] = "2".into();
        let recovered = history.observe(&m, &m.rpc_url, &status, 141).unwrap();
        assert_eq!(recovered.advanced_at, 141);
        status["certifiedThrough"] = "1".into();
        assert!(history.observe(&m, &m.rpc_url, &status, 146).is_err());
        status["certifiedThrough"] = "2".into();
        assert!(history.observe(&m, &m.rpc_url, &status, 202).is_err());
        history.retain(&[]);
        assert!(history.0.is_empty());
    }
    #[test]
    fn no_expired_or_implicit_cloud_endpoints() {
        assert!(endpoint("http://127.0.0.1:19200", false).is_err());
        assert!(endpoint("http://127.0.0.1:19200", true).is_ok());
        for url in [
            "http://old.tondi.network:19200",
            "http://169.254.169.254",
            "http://0.0.0.0:19200",
            "http://127.0.0.1:19200/a",
            "http://user@127.0.0.1:19200",
        ] {
            assert!(endpoint(url, true).is_err());
        }
    }
    #[test]
    fn dns_is_authoritative_bounded_and_expires() {
        use hickory_proto::op::Query;
        let m = manifest();
        let zone = Name::from_ascii("seed.tondi.test.").unwrap();
        let s = serde_json::json!({"chain":m.chain,"protocol":m.protocol,"genesis":m.genesis,"network":m.network,"chainTrusted":true,"certifiedThrough":"1","head":"03".repeat(32)});
        let p = checked_peer(&m, &m.rpc_url, &s, None, 10).unwrap();
        let mut q = Message::new();
        q.set_id(7).add_query(Query::query(
            Name::from_ascii("_tondi-rpc._tcp.seed.tondi.test.").unwrap(),
            RecordType::SRV,
        ));
        let a = Message::from_vec(
            &response(
                &q.to_vec().unwrap(),
                &zone,
                &m,
                std::slice::from_ref(&p),
                20,
                true,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(a.answers().len(), 1);
        assert!(!a.recursion_available());
        let expired =
            Message::from_vec(&response(&q.to_vec().unwrap(), &zone, &m, &[p], 42, true).unwrap())
                .unwrap();
        assert!(expired.answers().is_empty());
    }
}
