//! The way between a worker and the controller, which cuts or holds a download.

use crate::rig::PATIENCE;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

/// What the proxy does with a connection that has brought the worker this many bytes: only a
/// download does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Link {
    Open,
    HoldAt(usize),
    /// Once.
    CutAt(usize),
}

pub(super) struct Proxy {
    pub(super) address: SocketAddr,
    pub(super) controller: watch::Sender<SocketAddr>,
    pub(super) link: watch::Sender<Link>,
    held: watch::Sender<bool>,
    /// Bytes brought to workers.
    pub(super) brought: AtomicU64,
    pub(super) cuts: AtomicU32,
}

impl Proxy {
    pub(super) async fn start(controller: SocketAddr) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let this = Arc::new(Self {
            address: listener.local_addr().unwrap(),
            controller: watch::Sender::new(controller),
            link: watch::Sender::new(Link::Open),
            held: watch::Sender::new(false),
            brought: AtomicU64::new(0),
            cuts: AtomicU32::new(0),
        });
        let proxy = Arc::clone(&this);
        tokio::spawn(async move {
            while let Ok((worker, _)) = listener.accept().await {
                let proxy = Arc::clone(&proxy);
                tokio::spawn(async move { proxy.connection(worker).await });
            }
        });
        this
    }

    async fn connection(&self, worker: TcpStream) {
        let to = *self.controller.borrow();
        let Ok(controller) = TcpStream::connect(to).await else { return };
        let (mut from_worker, mut to_worker) = worker.into_split();
        let (mut from_controller, mut to_controller) = controller.into_split();
        let up = async {
            let _ = tokio::io::copy(&mut from_worker, &mut to_controller).await;
        };
        let down = async {
            let (mut brought, mut buffer) = (0, vec![0; 16 << 10]);
            while let Ok(n) = from_controller.read(&mut buffer).await {
                brought += n;
                let link = *self.link.borrow();
                match link {
                    Link::HoldAt(at) if brought >= at => {
                        self.held.send_replace(true);
                        self.link.subscribe().wait_for(|l| !matches!(l, Link::HoldAt(_))).await.unwrap();
                    }
                    Link::CutAt(at) if brought >= at => {
                        self.cuts.fetch_add(1, Ordering::SeqCst);
                        self.link.send_replace(Link::Open);
                        return;
                    }
                    _ => {}
                }
                if n == 0 || to_worker.write_all(&buffer[..n]).await.is_err() {
                    return;
                }
                self.brought.fetch_add(n as u64, Ordering::SeqCst);
            }
        };
        // Either side's end is the connection's.
        tokio::select! { () = up => {}, () = down => {} }
    }

    /// Waits until a download is held.
    pub(super) async fn holds(&self) {
        let mut held = self.held.subscribe();
        tokio::time::timeout(PATIENCE, held.wait_for(|h| *h)).await.expect("no download was held").unwrap();
    }
}
