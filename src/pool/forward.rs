//! Coordinator-side `KVRPC/1` tunnel client and loopback forwarder (ADR 0016).
//!
//! Connects to a worker's `KVRPC/1` gateway (`src/device/gateway.rs`), presents
//! a freshly signed Ed25519 ticket, and either measures RTT (`KVRPC/1-PING`) or
//! bridges a local `llama-server --rpc` loopback connection (`KVRPC/1`).

use crate::device::gateway::{PING, PROTOCOL};
use crate::pool::crypto::{CoordinatorKey, TicketInput, DEFAULT_TICKET_TTL_SECS};
use crate::pool::state::now_unix;
use anyhow::{anyhow, Context, Result};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// Open a `KVRPC/1-PING` handshake against `worker_addr` and return round-trip
/// latency in milliseconds. Fails closed if the gateway refuses the ticket.
pub async fn ping_worker(worker_addr: SocketAddr, ticket: &str, timeout: Duration) -> Result<f64> {
    let started = Instant::now();
    let line = tokio::time::timeout(timeout, async {
        let mut stream = TcpStream::connect(worker_addr)
            .await
            .with_context(|| format!("Could not connect to worker gateway at {worker_addr}"))?;
        let preamble = format!("{PING} {ticket}\n");
        stream.write_all(preamble.as_bytes()).await?;
        stream.flush().await?;
        let mut reader = BufReader::new(stream);
        let mut reply = String::new();
        reader.read_line(&mut reply).await?;
        Ok::<String, anyhow::Error>(reply)
    })
    .await
    .map_err(|_| anyhow!("Worker ping to {worker_addr} timed out"))??;

    if line.trim() != "PONG" {
        return Err(anyhow!(
            "Worker gateway at {worker_addr} refused ping: {}",
            line.trim()
        ));
    }
    Ok(started.elapsed().as_secs_f64() * 1000.0)
}

/// Target identity for one worker forwarder.
#[derive(Clone)]
pub struct ForwardTarget {
    pub worker_addr: SocketAddr,
    pub key: Arc<CoordinatorKey>,
    pub pool_id: String,
    pub coord_id: String,
    pub coord_peer_ip: String,
    pub device_id: String,
    pub plan_version: i64,
}

/// Bind a loopback forwarder (`127.0.0.1:0`) that dials `target.worker_addr`
/// with a fresh `KVRPC/1` ticket for each incoming connection and pipes bytes
/// both ways.
pub async fn spawn_forwarder(target: ForwardTarget) -> Result<(SocketAddr, JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("Could not bind loopback RPC forwarder")?;
    let local_addr = listener.local_addr()?;

    let handle = tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let t = target.clone();
            tokio::spawn(async move {
                if let Err(err) = bridge_one(client, t.clone()).await {
                    eprintln!(
                        "warning: KVRPC/1 forwarder to {} failed: {err}",
                        t.worker_addr
                    );
                }
            });
        }
    });

    Ok((local_addr, handle))
}

async fn bridge_one(mut client: TcpStream, target: ForwardTarget) -> Result<()> {
    let ticket = target.key.sign_ticket(&TicketInput {
        pool_id: &target.pool_id,
        coord_id: &target.coord_id,
        device_id: &target.device_id,
        peer_ip: &target.coord_peer_ip,
        plan_version: target.plan_version,
        now_unix: now_unix() as i64,
        ttl_secs: DEFAULT_TICKET_TTL_SECS,
    })?;

    let _ = client.set_nodelay(true);
    let mut upstream = TcpStream::connect(target.worker_addr).await?;
    let _ = upstream.set_nodelay(true);
    let preamble = format!("{PROTOCOL} {ticket}\n");
    upstream.write_all(preamble.as_bytes()).await?;
    upstream.flush().await?;

    let mut reader = BufReader::new(upstream);
    let mut reply = String::new();
    reader.read_line(&mut reply).await?;
    if reply.trim() != "OK" {
        return Err(anyhow!("Worker gateway refused tunnel: {}", reply.trim()));
    }

    let mut upstream = reader.into_inner();
    let _ = tokio::io::copy_bidirectional_with_sizes(
        &mut client,
        &mut upstream,
        256 * 1024,
        256 * 1024,
    )
    .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::gateway::{Config as GatewayConfig, Gateway, Upstream};
    use crate::device::ticket::PinnedKey;
    use std::sync::RwLock;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn ping_and_forwarder_work_end_to_end_against_real_kvrpc1_gateway() {
        let (key, _) = CoordinatorKey::generate().unwrap();
        let key = Arc::new(key);
        let pinned = PinnedKey::from_pem(key.public_pem()).unwrap();

        // Echo server standing in for loopback rpc-server.
        let rpc_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rpc_port = rpc_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = rpc_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 64];
                    if let Ok(n) = s.read(&mut buf).await {
                        let _ = s.write_all(&buf[..n]).await;
                    }
                });
            }
        });

        // Real KVRPC/1 gateway from src/device/gateway.rs.
        let upstream = Arc::new(RwLock::new(Some(Upstream::Tcp(rpc_port))));
        let gw = Gateway::new(GatewayConfig {
            key: pinned,
            device_id: "dev-1".into(),
            upstream,
            node_tag: None,
            tailscale: None,
            log: None,
            on_log: None,
            now: crate::device::gateway::system_now,
        });
        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = gw.serve(gw_listener).await;
        });

        // 1. Valid ping succeeds and measures RTT.
        let ticket = key
            .sign_ticket(&TicketInput {
                pool_id: "pool-1",
                coord_id: "coord-1",
                device_id: "dev-1",
                peer_ip: "127.0.0.1",
                plan_version: 1,
                now_unix: now_unix() as i64,
                ttl_secs: 60,
            })
            .unwrap();
        let rtt = ping_worker(gw_addr, &ticket, Duration::from_secs(3))
            .await
            .unwrap();
        assert!(rtt >= 0.0);

        // 2. Bad ticket is refused fail-closed.
        assert!(ping_worker(gw_addr, "bad.ticket", Duration::from_secs(3))
            .await
            .is_err());

        // 3. Forwarder opens authenticated tunnel and pipes bytes to echo upstream.
        let (fwd_addr, fwd_task) = spawn_forwarder(ForwardTarget {
            worker_addr: gw_addr,
            key: key.clone(),
            pool_id: "pool-1".into(),
            coord_id: "coord-1".into(),
            coord_peer_ip: "127.0.0.1".into(),
            device_id: "dev-1".into(),
            plan_version: 1,
        })
        .await
        .unwrap();

        let mut client = TcpStream::connect(fwd_addr).await.unwrap();
        client.write_all(b"ggml-tensor").await.unwrap();
        let mut echoed = [0u8; 11];
        client.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"ggml-tensor");
        fwd_task.abort();

        // 4. Forwarder against wrong device_id gets refused cleanly without leaking bytes.
        let (bad_fwd, bad_task) = spawn_forwarder(ForwardTarget {
            worker_addr: gw_addr,
            key,
            pool_id: "pool-1".into(),
            coord_id: "coord-1".into(),
            coord_peer_ip: "127.0.0.1".into(),
            device_id: "wrong-dev".into(),
            plan_version: 1,
        })
        .await
        .unwrap();
        let mut rejected = TcpStream::connect(bad_fwd).await.unwrap();
        let mut buf = [0u8; 8];
        let n = rejected.read(&mut buf).await.unwrap();
        assert_eq!(n, 0);
        bad_task.abort();
    }
}
