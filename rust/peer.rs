//! The host's P2P service over iroh (which authenticates the host's key, crosses home routers and relays
//! when it must). One stream per request: `pack` → the pack JSON; `file <hash> <offset>` → `1` and the
//! file's bytes from where they are on the host's disk, or `0`. Only files the published pack names.
//! Reports go the other way: `offer` + JSON waits for the host's yes (`1` + the offsets to resume
//! from) or no (`0`); then `put <index> <offset>` + bytes, only on the connection that was accepted.
use crate::{
    files,
    pack::Pack,
    reports::{self, Offer},
    store::Store,
    Error, Result,
};
use iroh::{
    endpoint::{presets, BindOpts, Connection, RelayMode},
    protocol::{AcceptError, ProtocolHandler, Router},
    Endpoint, EndpointAddr, EndpointId, SecretKey,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

const ALPN: &[u8] = b"sms/5";
const STREAMS: usize = 8;

/// What the host serves: its pack, its own files (`local`), and for the rest the archive member each
/// is in, extracted on first request into `extracted` (the host is everyone's fallback).
#[derive(Debug, Serialize, Deserialize)]
pub struct Published {
    pub pack: Pack,
    pub local: BTreeMap<String, PathBuf>,
    pub members: BTreeMap<String, (PathBuf, String)>,
    pub extracted: PathBuf,
}

impl Published {
    /// Where a file's bytes are on this machine (extracting an archive member the first time).
    pub fn file(&self, hash: &str) -> Result<Option<PathBuf>> {
        if let Some(p) = self.local.get(hash) {
            return Ok(Some(p.clone()));
        }
        let Some((archive, member)) = self.members.get(hash) else {
            return Ok(None);
        };
        let done = self.extracted.join(hash);
        if !done.is_file() {
            std::fs::create_dir_all(&self.extracted)?;
            let temp = tempfile::NamedTempFile::new_in(&self.extracted)?;
            crate::archive::extract(archive, &[member.clone()].into(), |_, r| {
                let mut out = crate::hash::Writer {
                    inner: temp.as_file(),
                    hasher: blake3::Hasher::new(),
                };
                std::io::copy(r, &mut out)?;
                if out.hasher.finalize().to_hex().as_str() != hash {
                    return Err(Error::new(
                        "archive_changed",
                        format!("{} no longer holds {member}.", archive.display()),
                    ));
                }
                Ok(())
            })?;
            temp.persist(&done).map_err(|e| Error::from(e.error))?;
        }
        Ok(Some(done))
    }

    /// A file compressed (once, kept beside the extracted ones); None where that saves under a
    /// tenth or the file is not published.
    pub fn compressed(&self, hash: &str) -> Result<Option<PathBuf>> {
        let Some(path) = self.file(hash)? else {
            return Ok(None);
        };
        let (packed, not_worth) = (
            self.extracted.join(format!("{hash}.zst")),
            self.extracted.join(format!("{hash}.raw")),
        );
        if packed.is_file() {
            return Ok(Some(packed));
        }
        if not_worth.is_file() {
            return Ok(None);
        }
        std::fs::create_dir_all(&self.extracted)?;
        let temp = tempfile::NamedTempFile::new_in(&self.extracted)?;
        let size = crate::patch::compress(&path, temp.path())?;
        if size.saturating_mul(10) > std::fs::metadata(&path)?.len().saturating_mul(9) {
            std::fs::write(&not_worth, b"")?;
            return Ok(None);
        }
        temp.persist(&packed).map_err(|e| Error::from(e.error))?;
        Ok(Some(packed))
    }
}

fn failure(e: impl std::fmt::Display) -> Error {
    Error::new(
        "peer_unavailable",
        format!("Couldn't reach the host ({e}). The host must have `sms host` running."),
    )
}
fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?)
}

/// The host's iroh key, made on first use.
pub fn secret(path: &Path) -> Result<SecretKey> {
    if let Ok(bytes) = std::fs::read(path) {
        let key: [u8; 32] = bytes
            .try_into()
            .map_err(|_| Error::new("invalid_key", "The host key file is damaged."))?;
        return Ok(SecretKey::from_bytes(&key));
    }
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).map_err(|e| Error::new("io_error", e.to_string()))?;
    files::write_atomic(path, &key)?;
    #[cfg(unix)]
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(SecretKey::from_bytes(&key))
}

/// How a connection reaches the other side now: `direct`, `relay` (through a public relay server,
/// far slower: neither router let the other in), or `none` while it is still being worked out.
fn route(conn: &Connection) -> &'static str {
    match conn.paths().iter().find(|p| p.is_selected()) {
        Some(p) if p.is_relay() => "relay",
        Some(_) => "direct",
        None => "none",
    }
}

/// What one friend's connection took.
#[derive(Default)]
struct Sent {
    files: AtomicU64,
    bytes: AtomicU64,
}

/// Where reports from friends go, and who decides: `ask` sees each offer and says yes or no.
pub struct Inbox {
    pub dir: PathBuf,
    pub ask: Box<dyn Fn(&Offer) -> bool + Send + Sync>,
}

/// One connection's accepted offer: the files it may now send, and where each goes.
type Accepted = Mutex<Option<(Offer, Vec<PathBuf>)>>;
/// An accepted offer, where each file goes, and the offset each resumes from.
type Decided = (Offer, Vec<PathBuf>, Vec<u64>);

/// The pack as JSON and gzipped, what is published, and where reports go.
#[derive(Clone)]
struct Handler(Arc<(Vec<u8>, Published, Option<Inbox>)>, Arc<Vec<u8>>);

impl std::fmt::Debug for Handler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Handler")
    }
}

/// A request's first line (up to `\n` or the stream's end) and the bytes read past it.
async fn header(recv: &mut iroh::endpoint::RecvStream) -> Result<(String, Vec<u8>)> {
    let mut got = vec![];
    let mut buf = [0u8; 512];
    while !got.contains(&b'\n') && got.len() < 512 {
        match recv.read(&mut buf).await.map_err(failure)? {
            Some(n) => got.extend_from_slice(&buf[..n]),
            None => break,
        }
    }
    let end = got.iter().position(|b| *b == b'\n').unwrap_or(got.len());
    let rest = got.get(end + 1..).unwrap_or_default().to_vec();
    got.truncate(end);
    Ok((String::from_utf8_lossy(&got).into_owned(), rest))
}

impl Handler {
    async fn answer(
        &self,
        mut send: iroh::endpoint::SendStream,
        mut recv: iroh::endpoint::RecvStream,
        sent: &Sent,
        accepted: &Accepted,
    ) -> Result<()> {
        let (request, rest) = header(&mut recv).await?;
        let mut words = request.split_whitespace();
        let first = words.next();
        if first == Some("offer") {
            return self.offer(send, recv, rest, accepted).await;
        }
        if first == Some("put") {
            let index = words.next().and_then(|w| w.parse::<usize>().ok());
            let offset = words.next().and_then(|w| w.parse::<u64>().ok());
            return self.put(send, recv, rest, index, offset, accepted).await;
        }
        match (
            first,
            words.next(),
            words.next().and_then(|o| o.parse::<u64>().ok()),
        ) {
            (Some("pack"), None, None) => send.write_all(&self.0 .0).await.map_err(failure)?,
            (Some("pack.gz"), None, None) => send.write_all(&self.1).await.map_err(failure)?,
            (Some("file"), Some(hash), Some(offset)) => {
                let (me, hash) = (self.clone(), hash.to_owned());
                let path = tokio::task::spawn_blocking(move || me.0 .1.file(&hash))
                    .await
                    .map_err(failure)??;
                match path {
                    Some(path) => {
                        let mut file = tokio::fs::File::open(path).await?;
                        file.seek(std::io::SeekFrom::Start(offset)).await?;
                        send.write_all(b"1").await.map_err(failure)?;
                        if sent.files.fetch_add(1, Ordering::Relaxed) == 0 {
                            crate::say(
                                "sending",
                                "A friend is getting files from you...",
                                serde_json::json!({}),
                            );
                        }
                        // Counted as it goes: the host sees the speed a friend gets.
                        let mut buf = vec![0u8; 256 << 10];
                        loop {
                            let n = file.read(&mut buf).await?;
                            if n == 0 {
                                break;
                            }
                            send.write_all(&buf[..n]).await.map_err(failure)?;
                            sent.bytes.fetch_add(n as u64, Ordering::Relaxed);
                        }
                    }
                    None => send.write_all(b"0").await.map_err(failure)?,
                }
            }
            // The same file compressed, where that is worth it: `1`, the compressed size (8 bytes,
            // little-endian), then its bytes from the offset; `2` where it is not (ask for `file`).
            (Some("zfile"), Some(hash), Some(offset)) => {
                let (me, hash) = (self.clone(), hash.to_owned());
                let packed = tokio::task::spawn_blocking(move || me.0 .1.compressed(&hash))
                    .await
                    .map_err(failure)??;
                match packed {
                    Some(path) => {
                        let mut file = tokio::fs::File::open(path).await?;
                        let total = file.metadata().await?.len();
                        file.seek(std::io::SeekFrom::Start(offset.min(total)))
                            .await?;
                        send.write_all(b"1").await.map_err(failure)?;
                        send.write_all(&total.to_le_bytes())
                            .await
                            .map_err(failure)?;
                        if sent.files.fetch_add(1, Ordering::Relaxed) == 0 {
                            crate::say(
                                "sending",
                                "A friend is getting files from you...",
                                serde_json::json!({}),
                            );
                        }
                        let mut buf = vec![0u8; 256 << 10];
                        loop {
                            let n = file.read(&mut buf).await?;
                            if n == 0 {
                                break;
                            }
                            send.write_all(&buf[..n]).await.map_err(failure)?;
                            sent.bytes.fetch_add(n as u64, Ordering::Relaxed);
                        }
                    }
                    None => send.write_all(b"2").await.map_err(failure)?,
                }
            }
            _ => return Err(Error::new("bad_request", "Unknown request.")),
        }
        send.finish().map_err(failure)?;
        Ok(())
    }

    /// A friend's offer: the host's yes or no, then where each file would resume.
    async fn offer(
        &self,
        mut send: iroh::endpoint::SendStream,
        mut recv: iroh::endpoint::RecvStream,
        mut body: Vec<u8>,
        accepted: &Accepted,
    ) -> Result<()> {
        let mut buf = [0u8; 16 << 10];
        while let Some(n) = recv.read(&mut buf).await.map_err(failure)? {
            body.extend_from_slice(&buf[..n]);
            if body.len() > 1 << 20 {
                return Err(Error::new("invalid_offer", "The offer is too long."));
            }
        }
        let offer: Offer = serde_json::from_slice(&body)?;
        let me = self.clone();
        let decided = tokio::task::spawn_blocking(move || -> Result<Option<Decided>> {
            offer.validate()?;
            let Some(inbox) = &me.0 .2 else {
                return Ok(None);
            };
            if !(inbox.ask)(&offer) {
                return Ok(None);
            }
            let (mut paths, mut offsets) = (vec![], vec![]);
            for f in &offer.files {
                let (path, here) = reports::destination(&inbox.dir, &offer.from, f)?;
                let part = std::fs::metadata(path.with_extension("part"))
                    .map(|m| m.len())
                    .unwrap_or(0);
                offsets.push(if here { f.size } else { part.min(f.size) });
                paths.push(path);
            }
            Ok(Some((offer, paths, offsets)))
        })
        .await
        .map_err(failure)??;
        match decided {
            Some((offer, paths, offsets)) => {
                *accepted.lock().unwrap() = Some((offer, paths));
                send.write_all(b"1").await.map_err(failure)?;
                send.write_all(&serde_json::to_vec(&offsets)?)
                    .await
                    .map_err(failure)?;
            }
            None => send.write_all(b"0").await.map_err(failure)?,
        }
        send.finish().map_err(failure)?;
        Ok(())
    }

    /// One accepted file's bytes from `offset`; checked and put in place once complete.
    async fn put(
        &self,
        mut send: iroh::endpoint::SendStream,
        mut recv: iroh::endpoint::RecvStream,
        first: Vec<u8>,
        index: Option<usize>,
        offset: Option<u64>,
        accepted: &Accepted,
    ) -> Result<()> {
        let target = {
            let a = accepted.lock().unwrap();
            match (a.as_ref(), index, offset) {
                (Some((offer, paths)), Some(i), Some(o)) if i < paths.len() => Some((
                    offer.from.clone(),
                    offer.files[i].clone(),
                    paths[i].clone(),
                    o,
                )),
                _ => None,
            }
        };
        let Some((from, file, dest, offset)) = target else {
            send.write_all(b"0").await.map_err(failure)?;
            send.finish().map_err(failure)?;
            return Err(Error::new(
                "not_accepted",
                "The host has not accepted that file.",
            ));
        };
        tokio::fs::create_dir_all(dest.parent().unwrap()).await?;
        let part = dest.with_extension("part");
        let mut out = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&part)
            .await?;
        let have = out.metadata().await?.len().min(offset);
        out.set_len(have).await?;
        out.seek(std::io::SeekFrom::Start(have)).await?;
        let mut written = have;
        let mut chunk = first;
        let mut buf = vec![0u8; 1 << 20];
        loop {
            if written + chunk.len() as u64 > file.size {
                return Err(Error::new(
                    "too_long",
                    format!("{} is longer than offered.", file.name),
                ));
            }
            out.write_all(&chunk).await?;
            written += chunk.len() as u64;
            match recv.read(&mut buf).await.map_err(failure)? {
                Some(n) => chunk = buf[..n].to_vec(),
                None => break,
            }
        }
        out.sync_all().await?;
        drop(out);
        let ok =
            written == file.size && crate::hash::file(&part).is_ok_and(|(_, h)| h == file.hash);
        if ok {
            tokio::fs::rename(&part, &dest).await?;
            crate::say(
                "received",
                &format!(
                    "Got {} from {from} ({}): {}",
                    file.name,
                    crate::size(file.size),
                    dest.display()
                ),
                serde_json::json!({"from": from, "file": file.name, "path": dest}),
            );
        } else if written == file.size {
            let _ = tokio::fs::remove_file(&part).await;
        }
        send.write_all(if ok { b"1" } else { b"0" })
            .await
            .map_err(failure)?;
        send.finish().map_err(failure)?;
        Ok(())
    }
}

impl ProtocolHandler for Handler {
    async fn accept(&self, connection: Connection) -> std::result::Result<(), AcceptError> {
        let sent = Arc::new(Sent::default());
        let accepted = Arc::new(Accepted::default());
        let mut streams = tokio::task::JoinSet::new();
        // What a friend is getting, how fast and by which route, every few seconds while it moves.
        let (watched, conn) = (sent.clone(), connection.clone());
        let watch = tokio::spawn(async move {
            let (mut before, mut said) = (0, "");
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let (now, by) = (watched.bytes.load(Ordering::Relaxed), route(&conn));
                if now == before {
                    continue;
                }
                if by == "relay" && said != "relay" {
                    crate::say(
                        "route",
                        "This friend reaches you through a relay server, which is slow: your routers would not connect directly. `sms host --port` with that UDP port forwarded on your router fixes it.",
                        serde_json::json!({"route": by}),
                    );
                }
                said = by;
                let rate = (now - before) / 5;
                crate::say(
                    "sending_progress",
                    &format!(
                        "Sending to a friend: {} so far, {}/s ({})",
                        crate::size(now),
                        crate::size(rate),
                        if by == "relay" {
                            "through a relay"
                        } else {
                            "direct"
                        }
                    ),
                    serde_json::json!({"bytes": now, "per_second": rate, "route": by}),
                );
                before = now;
            }
        });
        while let Ok((send, recv)) = connection.accept_bi().await {
            let (me, sent, accepted) = (self.clone(), sent.clone(), accepted.clone());
            streams.spawn(async move { me.answer(send, recv, &sent, &accepted).await });
        }
        while streams.join_next().await.is_some() {}
        watch.abort();
        let files = sent.files.load(Ordering::Relaxed);
        if files > 0 {
            let bytes = sent.bytes.load(Ordering::Relaxed);
            crate::say(
                "sent",
                &format!("Sent a friend {files} files ({}).", crate::size(bytes)),
                serde_json::json!({"files": files, "bytes": bytes}),
            );
        }
        Ok(())
    }
}

/// Serves `published` (and takes reports into `inbox`, if any) until `stop` says so; `ready` gets
/// the code (the endpoint id) once listening.
pub fn serve(
    key: SecretKey,
    published: Published,
    inbox: Option<Inbox>,
    bind: Option<SocketAddr>,
    port: Option<u16>,
    ready: impl FnOnce(&str),
    stop: impl Fn() -> bool,
) -> Result<()> {
    let pack = serde_json::to_vec(&published.pack)?;
    let gz = Arc::new(crate::pack::encode(&published.pack)?);
    runtime()?.block_on(async {
        let mut builder = Endpoint::builder(presets::N0).secret_key(key);
        if let Some(addr) = bind {
            builder = builder
                .relay_mode(RelayMode::Disabled)
                .bind_addr(addr)
                .map_err(failure)?;
        } else if let Some(port) = port {
            // A port that stays the same can be forwarded on the router: friends whose own router
            // will not let the host in then still connect directly.
            builder = builder
                .clear_ip_transports()
                .bind_addr(SocketAddr::from(([0, 0, 0, 0], port)))
                .map_err(failure)?
                .bind_addr_with_opts(
                    SocketAddr::from(([0u16; 8], port)),
                    BindOpts::default().set_is_required(false),
                )
                .map_err(failure)?;
        }
        let endpoint = builder.bind().await.map_err(|e| match port {
            Some(port) => Error::new(
                "port_in_use",
                format!("Couldn't listen on UDP port {port} ({e}): pick another with --port."),
            ),
            None => failure(e),
        })?;
        let id = endpoint.id().to_string();
        let router = Router::builder(endpoint)
            .accept(ALPN, Handler(Arc::new((pack, published, inbox)), gz))
            .spawn();
        ready(&id);
        while !stop() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        router.shutdown().await.map_err(failure)?;
        Ok(())
    })
}

async fn connect(code: &str, direct: Option<SocketAddr>) -> Result<(Endpoint, Connection)> {
    let id: EndpointId = code
        .trim()
        .parse()
        .map_err(|_| Error::new("invalid_code", "That is not an sms code."))?;
    let mut builder = Endpoint::builder(presets::N0);
    let mut addr = EndpointAddr::new(id);
    if let Some(a) = direct {
        builder = builder.relay_mode(RelayMode::Disabled);
        addr = addr.with_ip_addr(a);
    } else if std::env::var_os("SMS_RELAY_ONLY").is_some() {
        // For measuring the worst case: no direct route is tried.
        builder = builder.clear_ip_transports();
    }
    let endpoint = builder.bind().await.map_err(failure)?;
    let conn = tokio::time::timeout(Duration::from_secs(30), endpoint.connect(addr, ALPN))
        .await
        .map_err(failure)?
        .map_err(failure)?;
    Ok((endpoint, conn))
}

async fn ask(conn: &Connection, request: &str) -> Result<iroh::endpoint::RecvStream> {
    let (mut send, recv) = conn.open_bi().await.map_err(failure)?;
    send.write_all(request.as_bytes()).await.map_err(failure)?;
    send.finish().map_err(failure)?;
    Ok(recv)
}

/// The host's pack.
pub fn fetch_pack(code: &str, direct: Option<SocketAddr>) -> Result<Pack> {
    runtime()?.block_on(async {
        let (endpoint, conn) = connect(code, direct).await?;
        // Gzipped if the host can (an older host cuts the stream at the unknown request).
        let gz = match ask(&conn, "pack.gz").await {
            Ok(mut recv) => recv.read_to_end(256 << 20).await.unwrap_or_default(),
            Err(_) => vec![],
        };
        let bytes = if gz.is_empty() {
            ask(&conn, "pack")
                .await?
                .read_to_end(256 << 20)
                .await
                .map_err(failure)?
        } else {
            gz
        };
        conn.close(0u32.into(), b"done");
        endpoint.close().await;
        let pack = crate::pack::decode(&bytes)?;
        pack.validate()?;
        Ok(pack)
    })
}

/// One file wanted from the host.
#[derive(Clone, Debug)]
pub struct Want {
    pub hash: String,
    pub size: u64,
    /// Where it goes once whole and checked.
    pub dest: PathBuf,
    /// Ask for it compressed (not what is compressed already: archives, patches).
    pub compress: bool,
}

/// Fetches files (hash, size) from the host into the store, several at once; a cut file resumes.
pub fn fetch_files(
    code: &str,
    direct: Option<SocketAddr>,
    store: &Store,
    wanted: &[(String, u64)],
) -> Result<()> {
    let wants: Vec<Want> = wanted
        .iter()
        .map(|(hash, size)| Want {
            hash: hash.clone(),
            size: *size,
            dest: store.object(hash),
            compress: true,
        })
        .collect();
    fetch(code, direct, &wants, false).map(|_| ())
}

/// Fetches `wanted` from the host, small ones first, several at once; a cut file resumes. With
/// `optional`, what the host does not have (an older host: patches, whole archives) is left out and
/// its hashes returned; without, that is an error.
pub fn fetch(
    code: &str,
    direct: Option<SocketAddr>,
    wanted: &[Want],
    optional: bool,
) -> Result<Vec<String>> {
    if wanted.is_empty() {
        return Ok(vec![]);
    }
    let total: u64 = wanted.iter().map(|w| w.size).sum();
    crate::say(
        "from_host",
        &format!(
            "Connecting to the host for {} files ({})...",
            wanted.len(),
            crate::size(total)
        ),
        serde_json::json!({"files": wanted.len(), "bytes": total}),
    );
    runtime()?.block_on(async {
        let (endpoint, conn) = connect(code, direct).await?;
        // The route, once it is known and whenever it changes: a relay is many times slower.
        let watched = conn.clone();
        let watch = tokio::spawn(async move {
            // Every connection starts on the relay and moves to a direct route within seconds if
            // the routers allow one: the relay is only worth a line once it has stayed.
            let (mut said, mut on_relay) = ("none", 0);
            loop {
                let by = route(&watched);
                on_relay = if by == "relay" { on_relay + 1 } else { 0 };
                if by != said && (by == "direct" || on_relay >= 5) {
                    said = by;
                    crate::say(
                        "route",
                        if by == "relay" {
                            "Reaching the host through a relay server, which is slow: your routers would not connect directly. The host can fix this with `sms host --port` and that port forwarded on their router."
                        } else {
                            "Connected to the host directly."
                        },
                        serde_json::json!({"route": by}),
                    );
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
        let meter = Arc::new(crate::Meter::new("From the host", total));
        let gate = Arc::new(tokio::sync::Semaphore::new(STREAMS));
        // Whether the host answers `zfile` (an older one does not).
        let packs = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut jobs = tokio::task::JoinSet::new();
        // Small files first: none waits behind a large one for a turn.
        let mut order = wanted.to_vec();
        order.sort_by_key(|w| w.size);
        for want in order {
            let (conn, gate, meter, packs) =
                (conn.clone(), gate.clone(), meter.clone(), packs.clone());
            jobs.spawn(async move {
                let _turn = gate.acquire().await;
                let got = fetch_one(&conn, &want, &meter, &packs).await?;
                Ok::<_, Error>((!got).then_some(want.hash))
            });
        }
        let mut result = Ok(());
        let mut lacking = vec![];
        while let Some(done) = jobs.join_next().await {
            match done.map_err(failure).and_then(|r| r) {
                Ok(Some(hash)) if optional => lacking.push(hash),
                Ok(Some(hash)) => {
                    result = Err(Error::new(
                        "host_missing_file",
                        format!("The host no longer has {hash}: ask them to publish again."),
                    ))
                }
                Ok(None) => {}
                Err(e) => result = Err(e),
            }
        }
        watch.abort();
        conn.close(0u32.into(), b"done");
        endpoint.close().await;
        result?;
        meter.finish();
        crate::say(
            "from_host_done",
            &format!("Got {} files from the host.", wanted.len() - lacking.len()),
            serde_json::json!({"files": wanted.len() - lacking.len()}),
        );
        Ok(lacking)
    })
}

/// A file's bytes as they arrive: under the speed limit, counted, stoppable.
async fn receive(
    recv: &mut iroh::endpoint::RecvStream,
    out: &mut tokio::fs::File,
    mut each: impl FnMut(&[u8]),
) -> Result<()> {
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let want = crate::throttle::chunk(buf.len());
        let n = recv
            .read(&mut buf[..want])
            .await
            .map_err(failure)?
            .unwrap_or(0);
        if n == 0 {
            return Ok(());
        }
        crate::check_cancel()?;
        out.write_all(&buf[..n]).await?;
        each(&buf[..n]);
        tokio::time::sleep(crate::throttle::delay(n)).await;
    }
}

/// A file left partly here, opened to go on from its end (not append mode: Windows will not
/// truncate through it).
async fn resume(part: &Path, have: u64) -> Result<tokio::fs::File> {
    let mut out = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(part)
        .await?;
    out.set_len(have).await?;
    out.seek(std::io::SeekFrom::Start(have)).await?;
    Ok(out)
}

/// The file compressed, where the host offers that: true once it is in place.
async fn fetch_packed(
    conn: &Connection,
    want: &Want,
    meter: &crate::Meter,
    packs: &std::sync::atomic::AtomicBool,
) -> Result<bool> {
    let part = want.dest.with_extension("zpart");
    let have = tokio::fs::metadata(&part).await.map_or(0, |m| m.len());
    let mut recv = ask(conn, &format!("zfile {} {have}", want.hash)).await?;
    let mut flag = [0u8];
    if recv.read_exact(&mut flag).await.is_err() {
        // An older host cuts the stream at the unknown request.
        packs.store(false, Ordering::Relaxed);
        return Ok(false);
    }
    let mut total = [0u8; 8];
    if flag[0] != b'1' || recv.read_exact(&mut total).await.is_err() {
        let _ = tokio::fs::remove_file(&part).await;
        return Ok(false);
    }
    let total = u64::from_le_bytes(total).max(1);
    let have = have.min(total);
    let mut out = resume(&part, have).await?;
    // The meter counts the file's own bytes: each compressed byte stands for several.
    let scale = want.size as f64 / total as f64;
    let (mut got, mut counted) = (have, 0u64);
    let mut count = |n: u64| {
        got += n;
        let now = ((got as f64 * scale) as u64).min(want.size);
        meter.add(now - counted);
        counted = now;
    };
    count(0);
    receive(&mut recv, &mut out, |b| count(b.len() as u64)).await?;
    out.sync_all().await?;
    drop(out); // Windows will not rename or delete a file still open
    if got != total {
        return Err(failure("the transfer was cut"));
    }
    meter.add(want.size - counted);
    let (from, dest, hash, size) = (
        part.clone(),
        want.dest.clone(),
        want.hash.clone(),
        want.size,
    );
    let whole = tokio::task::spawn_blocking(move || -> Result<bool> {
        let temp = dest.with_extension("part");
        let mut ok = false;
        crate::patch::decompress(&from, |r| {
            let mut w = crate::hash::Writer {
                inner: std::fs::File::create(&temp)?,
                hasher: blake3::Hasher::new(),
            };
            std::io::copy(r, &mut w)?;
            ok = w.hasher.count() == size && w.hasher.finalize().to_hex().as_str() == hash;
            w.inner.sync_all()?;
            Ok(())
        })?;
        if ok {
            std::fs::rename(&temp, &dest)?;
        } else {
            let _ = std::fs::remove_file(&temp);
        }
        let _ = std::fs::remove_file(&from);
        Ok(ok)
    })
    .await
    .map_err(failure)??;
    if !whole {
        return Err(Error::new(
            "object_mismatch",
            format!("{} arrived damaged; run sync again.", want.hash),
        ));
    }
    Ok(true)
}

/// One file into place: false where the host does not have it.
async fn fetch_one(
    conn: &Connection,
    want: &Want,
    meter: &crate::Meter,
    packs: &std::sync::atomic::AtomicBool,
) -> Result<bool> {
    crate::check_cancel()?;
    let (hash, size, dest) = (want.hash.as_str(), want.size, want.dest.as_path());
    tokio::fs::create_dir_all(dest.parent().unwrap()).await?;
    let part = dest.with_extension("part");
    // Compressed where that helps and nothing of the plain file is here yet.
    if want.compress
        && size >= 64 << 10
        && packs.load(Ordering::Relaxed)
        && !tokio::fs::try_exists(&part).await.unwrap_or(false)
        && fetch_packed(conn, want, meter, packs).await?
    {
        return Ok(true);
    }
    let mut hasher = blake3::Hasher::new();
    let have = match tokio::fs::read(&part).await {
        Ok(bytes) if (bytes.len() as u64) < size => {
            hasher.update(&bytes);
            bytes.len() as u64
        }
        _ => 0,
    };
    let mut recv = ask(conn, &format!("file {hash} {have}")).await?;
    let mut flag = [0u8];
    recv.read_exact(&mut flag).await.map_err(failure)?;
    if flag[0] != b'1' {
        return Ok(false);
    }
    meter.add(have);
    let mut out = resume(&part, have).await?;
    receive(&mut recv, &mut out, |b| {
        hasher.update(b);
        meter.add(b.len() as u64);
    })
    .await?;
    out.sync_all().await?;
    drop(out); // Windows will not rename a file still open
    if hasher.count() != size || hasher.finalize().to_hex().as_str() != hash {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(Error::new(
            "object_mismatch",
            format!("{hash} arrived damaged; run sync again."),
        ));
    }
    tokio::fs::rename(&part, dest).await?;
    Ok(true)
}

/// Offers reports to the host and, once accepted, sends them (resuming cut files). `waiting` runs
/// while the host decides. False when the host said no.
pub fn send_reports(
    code: &str,
    direct: Option<SocketAddr>,
    offer: &Offer,
    paths: &[PathBuf],
    waiting: impl FnOnce(),
) -> Result<bool> {
    runtime()?.block_on(async {
        let (endpoint, conn) = connect(code, direct).await?;
        let mut body = b"offer\n".to_vec();
        body.extend(serde_json::to_vec(offer)?);
        let (mut send, mut recv) = conn.open_bi().await.map_err(failure)?;
        send.write_all(&body).await.map_err(failure)?;
        send.finish().map_err(failure)?;
        waiting();
        let answer = tokio::time::timeout(Duration::from_secs(600), recv.read_to_end(1 << 20))
            .await
            .map_err(|_| {
                Error::new(
                    "host_no_answer",
                    "The host did not answer within 10 minutes.",
                )
            })?
            .map_err(failure)?;
        if answer.first() != Some(&b'1') {
            conn.close(0u32.into(), b"done");
            endpoint.close().await;
            return Ok(false);
        }
        let offsets: Vec<u64> = serde_json::from_slice(&answer[1..])?;
        let total: u64 = offer
            .files
            .iter()
            .zip(&offsets)
            .map(|(f, o)| f.size - o.min(&f.size))
            .sum();
        let meter = crate::Meter::new("To the host", total);
        for (i, (f, path)) in offer.files.iter().zip(paths).enumerate() {
            crate::check_cancel()?;
            let offset = offsets.get(i).copied().unwrap_or(0).min(f.size);
            if offset == f.size {
                continue; // the host has it
            }
            let (mut send, mut recv) = conn.open_bi().await.map_err(failure)?;
            send.write_all(format!("put {i} {offset}\n").as_bytes())
                .await
                .map_err(failure)?;
            let mut file = tokio::fs::File::open(path).await?;
            file.seek(std::io::SeekFrom::Start(offset)).await?;
            let mut buf = vec![0u8; 1 << 20];
            loop {
                let n = tokio::io::AsyncReadExt::read(&mut file, &mut buf).await?;
                if n == 0 {
                    break;
                }
                crate::check_cancel()?;
                send.write_all(&buf[..n]).await.map_err(failure)?;
                meter.add(n as u64);
            }
            send.finish().map_err(failure)?;
            let ok = recv.read_to_end(16).await.map_err(failure)?;
            if ok != b"1" {
                return Err(Error::new(
                    "report_failed",
                    format!("{} did not arrive whole: send again (it resumes).", f.name),
                ));
            }
        }
        meter.finish();
        conn.close(0u32.into(), b"done");
        endpoint.close().await;
        Ok(true)
    })
}
