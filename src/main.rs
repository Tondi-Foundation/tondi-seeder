use anyhow::{Result, ensure};
use axum::{Json, Router, extract::State, routing::get};
use clap::Parser;
use hickory_proto::rr::Name;
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::RwLock,
};
use tondi_seeder::{Manifest, Peer, PeerObservations, endpoint, response};
#[derive(Parser)]
struct Args {
    #[arg(long)]
    manifest: PathBuf,
    #[arg(long, default_value = "127.0.0.1:19553")]
    dns_listen: SocketAddr,
    #[arg(long, default_value = "127.0.0.1:19210")]
    http_listen: SocketAddr,
    #[arg(long, default_value = "seed.tondi.test.")]
    zone: String,
    #[arg(long)]
    bootstrap: Vec<String>,
    #[arg(long)]
    allow_private: bool,
}
struct Discovery {
    manifest: Manifest,
    peers: RwLock<BTreeMap<String, Peer>>,
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}
async fn peers(State(s): State<Arc<Discovery>>) -> Json<serde_json::Value> {
    let p = s
        .peers
        .read()
        .await
        .values()
        .filter(|p| {
            now().saturating_sub(p.observed_at) <= 30 && now().saturating_sub(p.advanced_at) <= 60
        })
        .cloned()
        .collect::<Vec<_>>();
    Json(
        serde_json::json!({"chain":"testnet","protocol":"tondi-native","genesis":s.manifest.genesis,"network":s.manifest.network,"peers":p,"notice":"Discovery is not committee membership or trusted checkpoint approval."}),
    )
}
async fn probe(client: &reqwest::Client, url: &str) -> Result<serde_json::Value> {
    let mut r = client
        .get(format!("{}/v1/status", url.trim_end_matches('/')))
        .send()
        .await?
        .error_for_status()?;
    let mut data = Vec::new();
    while let Some(chunk) = r.chunk().await? {
        ensure!(
            data.len() + chunk.len() <= 1_048_576,
            "status response limit"
        );
        data.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&data)?)
}
async fn poll(s: Arc<Discovery>, bootstrap: Vec<String>, allow_private: bool) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut candidates = bootstrap;
    let mut observations = PeerObservations::default();
    loop {
        let mut next = BTreeMap::new();
        let mut found = std::collections::BTreeSet::new();
        for batch in candidates.chunks(8) {
            let mut jobs = tokio::task::JoinSet::new();
            for url in batch {
                let c = client.clone();
                let url = url.clone();
                jobs.spawn(async move {
                    let status = probe(&c, &url).await;
                    (url, status)
                });
            }
            while let Some(result) = jobs.join_next().await {
                let (url, Ok(status)) = result? else { continue };
                let Ok(peer) = observations.observe(&s.manifest, &url, &status, now()) else {
                    continue;
                };
                found.insert(url.clone());
                if let Some(members) = status["committee"]["members"].as_array() {
                    for m in members.iter().take(100) {
                        if let Some(url) = m["rpcAddress"].as_str()
                            && endpoint(url, allow_private).is_ok()
                            && found.len() < 64
                        {
                            found.insert(url.trim_end_matches('/').into());
                        }
                    }
                }
                next.insert(url, peer);
            }
        }
        candidates.iter().take(64).for_each(|s| {
            found.insert(s.clone());
        });
        candidates = found.into_iter().take(64).collect();
        observations.retain(&candidates);
        *s.peers.write().await = next;
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}
async fn dns_udp(s: Arc<Discovery>, zone: Name, address: SocketAddr) -> Result<()> {
    let socket = tokio::net::UdpSocket::bind(address).await?;
    let mut buf = [0; 4096];
    loop {
        let (n, from) = socket.recv_from(&mut buf).await?;
        let peers = s.peers.read().await.values().cloned().collect::<Vec<_>>();
        if let Ok(bytes) = response(&buf[..n], &zone, &s.manifest, &peers, now(), true) {
            socket.send_to(&bytes, from).await?;
        }
    }
}
async fn dns_tcp(s: Arc<Discovery>, zone: Name, address: SocketAddr) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(address).await?;
    let permits = Arc::new(tokio::sync::Semaphore::new(32));
    loop {
        let (mut stream, _) = listener.accept().await?;
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            continue;
        };
        let s = s.clone();
        let zone = zone.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ = tokio::time::timeout(Duration::from_secs(3), async {
                let n = stream.read_u16().await? as usize;
                ensure!(n <= 4096, "DNS frame limit");
                let mut buf = vec![0; n];
                stream.read_exact(&mut buf).await?;
                let peers = s.peers.read().await.values().cloned().collect::<Vec<_>>();
                let bytes = response(&buf, &zone, &s.manifest, &peers, now(), false)?;
                stream.write_u16(bytes.len() as u16).await?;
                stream.write_all(&bytes).await?;
                Ok::<_, anyhow::Error>(())
            })
            .await;
        });
    }
}
#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let manifest: Manifest = serde_json::from_slice(&std::fs::read(args.manifest)?)?;
    manifest.validate()?;
    let mut bootstrap = args.bootstrap;
    if bootstrap.is_empty() {
        bootstrap.push(manifest.rpc_url.clone());
    }
    ensure!(bootstrap.len() <= 64, "bootstrap endpoint limit");
    for url in &bootstrap {
        endpoint(url, args.allow_private)?;
    }
    let zone = Name::from_ascii(&args.zone)?;
    ensure!(!zone.is_root(), "non-root authoritative zone required");
    let s = Arc::new(Discovery {
        manifest,
        peers: RwLock::new(BTreeMap::new()),
    });
    let http = tokio::net::TcpListener::bind(args.http_listen).await?;
    let app = Router::new()
        .route("/v1/peers", get(peers))
        .route("/v1/health", get(peers))
        .with_state(s.clone());
    println!(
        "Tondi Testnet discovery: DNS {} (UDP/TCP), HTTP {}; no embedded cloud peers",
        args.dns_listen, args.http_listen
    );
    tokio::select! {r=poll(s.clone(),bootstrap,args.allow_private)=>r?,r=dns_udp(s.clone(),zone.clone(),args.dns_listen)=>r?,r=dns_tcp(s,zone,args.dns_listen)=>r?,r=axum::serve(http,app)=>r?,r=tokio::signal::ctrl_c()=>r?}
    Ok(())
}
