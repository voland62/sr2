use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use async_tungstenite::tungstenite::Message;
use async_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use futures::channel::mpsc::{UnboundedSender, unbounded};
use futures::channel::oneshot;
use futures::{FutureExt, StreamExt, select};
use matchbox_protocol::{JsonPeerEvent, JsonPeerRequest, PeerId};
use smol::net::{TcpListener, TcpStream};
use uuid::Uuid;

type RoomMap = BTreeMap<String, BTreeMap<PeerId, UnboundedSender<Message>>>;

/// Handle to a background signaling server spawned in-process that can be explicitly stopped.
pub struct SignalingServerHandle {
    addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl SignalingServerHandle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stops accepting new connections and closes all active client WebSockets.
    pub fn shutdown(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for SignalingServerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Starts a full-mesh Matchbox-compatible WebRTC signaling server on `bind_addr` and returns
/// a [`SignalingServerHandle`] that stops the server and closes client WebSockets on demand.
pub fn spawn_signaling_server_handle(bind_addr: &str) -> std::io::Result<SignalingServerHandle> {
    let listener = smol::block_on(TcpListener::bind(bind_addr))?;
    let local_addr = listener.local_addr()?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel();

    std::thread::Builder::new()
        .name("sr2-signaling-server".to_string())
        .spawn(move || {
            smol::block_on(serve_listener_until(listener, false, Some(shutdown_rx)));
        })?;

    Ok(SignalingServerHandle {
        addr: local_addr,
        shutdown_tx: Some(shutdown_tx),
    })
}

/// Starts a full-mesh Matchbox-compatible WebRTC signaling server on `bind_addr`.
///
/// Returns the actual bound [`SocketAddr`] (useful when passing port `0` in tests)
/// and runs the accept loop in a detached background `smol` executor thread.
pub fn spawn_signaling_server(bind_addr: &str) -> std::io::Result<SocketAddr> {
    let listener = smol::block_on(TcpListener::bind(bind_addr))?;
    let local_addr = listener.local_addr()?;

    std::thread::Builder::new()
        .name("sr2-signaling-server".to_string())
        .spawn(move || {
            smol::block_on(serve_listener_until(listener, false, None));
        })?;

    Ok(local_addr)
}

/// Runs the Matchbox-compatible WebRTC signaling server forever on `bind_addr`.
pub fn run_signaling_server_blocking(bind_addr: &str) -> std::io::Result<()> {
    smol::block_on(async move {
        let listener = TcpListener::bind(bind_addr).await?;
        let local_addr = listener.local_addr()?;
        println!("SR2 Matchbox Signaling Server listening on ws://{local_addr}/<room_id>");
        println!("No hard peer cap (full-mesh WebRTC). Press Ctrl+C to stop.");
        let _ = std::io::Write::flush(&mut std::io::stdout());
        serve_listener_until(listener, true, None).await;
        Ok(())
    })
}

async fn serve_listener_until(
    listener: TcpListener,
    verbose: bool,
    shutdown_rx: Option<oneshot::Receiver<()>>,
) {
    let rooms: Arc<Mutex<RoomMap>> = Arc::new(Mutex::new(BTreeMap::new()));
    let mut active_tasks: Vec<smol::Task<()>> = Vec::new();

    if let Some(shutdown_rx) = shutdown_rx {
        let mut shutdown_fut = shutdown_rx.fuse();
        loop {
            let mut accept_fut = Box::pin(listener.accept()).fuse();
            select! {
                _ = shutdown_fut => {
                    break;
                }
                accepted = accept_fut => {
                    let Ok((stream, _peer_addr)) = accepted else {
                        break;
                    };
                    let rooms = Arc::clone(&rooms);
                    active_tasks.push(smol::spawn(async move {
                        handle_connection(stream, rooms, verbose).await;
                    }));
                }
            }
        }
        // Simulate server crash/stop: cancel all active WebSocket tasks and drop sockets immediately
        // without sending PeerLeft so established WebRTC DataChannels stay untouched.
        for task in active_tasks {
            let _ = task.cancel().await;
        }
        drop(listener);
        rooms.lock().expect("rooms lock poisoned").clear();
    } else {
        while let Ok((stream, _peer_addr)) = listener.accept().await {
            let rooms = Arc::clone(&rooms);
            smol::spawn(async move {
                handle_connection(stream, rooms, verbose).await;
            })
            .detach();
        }
    }
}

async fn handle_connection(stream: TcpStream, rooms: Arc<Mutex<RoomMap>>, verbose: bool) {
    let mut captured_room = String::from("arena-1");

    let ws_stream = match async_tungstenite::accept_hdr_async(
        stream,
        |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
            let path = req.uri().path().trim_matches('/');
            if !path.is_empty() {
                captured_room = path.to_string();
            }
            Ok(resp)
        },
    )
    .await
    {
        Ok(ws) => ws,
        Err(_) => return,
    };

    let peer_id = PeerId(Uuid::new_v4());
    let (tx, mut rx) = unbounded::<Message>();

    // Register peer and follow Matchbox full-mesh handshake rule:
    // 1. Send IdAssigned(peer_id) to the newcomer.
    // 2. Send NewPeer(peer_id) to every existing peer in the room so they send WebRTC offers.
    {
        let mut guard = rooms.lock().expect("rooms lock poisoned");
        let room = guard.entry(captured_room.clone()).or_default();

        let id_assigned = Message::Text(JsonPeerEvent::IdAssigned(peer_id).to_string().into());
        let _ = tx.unbounded_send(id_assigned);

        let new_peer_msg = Message::Text(JsonPeerEvent::NewPeer(peer_id).to_string().into());
        for existing_tx in room.values() {
            let _ = existing_tx.unbounded_send(new_peer_msg.clone());
        }

        room.insert(peer_id, tx.clone());
        if verbose {
            println!("[room:{captured_room}] +peer {peer_id} (total={})", room.len());
        }
    }

    let (mut ws_sink, mut ws_incoming) = ws_stream.split();

    let writer_task = smol::spawn(async move {
        while let Some(msg) = rx.next().await {
            if ws_sink.send(msg).await.is_err() {
                break;
            }
        }
    });

    while let Some(item) = ws_incoming.next().await {
        let Ok(msg) = item else {
            break;
        };
        match msg {
            Message::Text(text) => {
                if let Ok(req) = text.as_str().parse::<JsonPeerRequest>() {
                    match req {
                        JsonPeerRequest::Signal { receiver, data } => {
                            if verbose {
                                let kind = data
                                    .as_object()
                                    .and_then(|m| m.keys().next())
                                    .map(String::as_str)
                                    .unwrap_or("unknown");
                                println!("[room:{captured_room}] signal {kind}: {peer_id} -> {receiver}");
                            }
                            let event = JsonPeerEvent::Signal {
                                sender: peer_id,
                                data,
                            };
                            let out = Message::Text(event.to_string().into());
                            let guard = rooms.lock().expect("rooms lock poisoned");
                            if let Some(target_tx) = guard
                                .get(&captured_room)
                                .and_then(|room| room.get(&receiver))
                            {
                                let _ = target_tx.unbounded_send(out);
                            }
                        }
                        JsonPeerRequest::KeepAlive => {}
                    }
                } else if verbose {
                    println!("[room:{captured_room}] unparsed text from {peer_id}: {text}");
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    // Cleanup on disconnect and notify remaining peers in the room
    {
        let mut guard = rooms.lock().expect("rooms lock poisoned");
        if let Some(room) = guard.get_mut(&captured_room) {
            room.remove(&peer_id);
            if verbose {
                println!("[room:{captured_room}] -peer {peer_id} (total={})", room.len());
            }
            let left_msg = Message::Text(JsonPeerEvent::PeerLeft(peer_id).to_string().into());
            for remaining_tx in room.values() {
                let _ = remaining_tx.unbounded_send(left_msg.clone());
            }
            if room.is_empty() {
                guard.remove(&captured_room);
            }
        }
    }

    drop(tx);
    let _ = writer_task.cancel().await;
}
