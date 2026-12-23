//! Runners over HTTP, on this machine only: `POST /lease?env=ID` gives a job and its deadline,
//! `PUT /receipts/ID?lease=N` brings the receipt.
//!
//! Whoever can post a receipt can merge anything. So every request is signed with a secret that
//! only root can read, and nothing is read from a client beyond its head before that is checked.
//! Answers are signed too: another process may be listening on the port while the gate is down.

use crate::env::Env;
use crate::gate::{MAIN, QUEUE, REMOTE, merge_tree, remote, step};
use crate::git::{Repo, Tree};
use crate::lease::{Board, Job, Refused};
use crate::receipt::Receipt;
use crate::record::{Request, record};
use crate::store;
use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const HEAD: usize = 8 << 10;
const BODY: usize = 32 << 20;
const CONNECTIONS: usize = 64;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// Between two looks for work, or two tries to reach the gate.
const PAUSE: Duration = Duration::from_millis(500);
/// Tries to deliver a receipt. After that the gate runs the target again.
const DELIVERIES: u32 = 20;

/// Shared by the gate and its runners.
#[derive(Clone)]
pub struct Secret(Vec<u8>);

impl Secret {
    pub fn read(path: &Path) -> Result<Self> {
        let at = || format!("--secret-file {}", path.display());
        let mut file = std::fs::File::open(path).with_context(at)?;
        let meta = file.metadata()?;
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
            bail!("{}: must be yours, with mode 600", at());
        }
        let mut secret = vec![];
        file.read_to_end(&mut secret)?;
        if secret.len() < 32 {
            bail!("{}: needs at least 32 random bytes", at());
        }
        Ok(Self(secret))
    }

    /// Of all the parts, each with its length.
    fn sign(&self, parts: &[&[u8]]) -> String {
        let mut message = vec![];
        for part in parts {
            message.extend((part.len() as u64).to_le_bytes());
            message.extend(*part);
        }
        self.hmac(&message)
    }

    /// HMAC-SHA256 (RFC 2104).
    fn hmac(&self, message: &[u8]) -> String {
        let mut key = [0; 64];
        if self.0.len() > key.len() {
            key[..32].copy_from_slice(&Sha256::digest(&self.0));
        } else {
            key[..self.0.len()].copy_from_slice(&self.0);
        }
        let inner = Sha256::new_with_prefix(key.map(|b| b ^ 0x36)).chain_update(message);
        let outer = Sha256::new_with_prefix(key.map(|b| b ^ 0x5c));
        crate::hex(outer.chain_update(inner.finalize()))
    }
}

fn sign_answer(secret: &Secret, nonce: &str, status: u16, body: &[u8]) -> String {
    let status = status.to_string();
    secret.sign(&[b"answer", nonce.as_bytes(), status.as_bytes(), body])
}

/// Takes the same time wherever the difference is.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (a, b)| d | (a ^ b)) == 0
}

#[derive(Serialize, Deserialize)]
struct Leased {
    lease: u64,
    /// Seconds until the job goes to someone else. A later receipt is still welcome.
    deadline_s: u64,
    job: Job,
}

/// Read until the head of a message is complete; returns it and what came after it.
fn read_head(stream: &mut TcpStream) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut data = vec![];
    let mut chunk = [0; 2048];
    loop {
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = data.split_off(end + 4);
            return Ok((data, rest));
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 || data.len() + n > HEAD {
            bail!("no complete head");
        }
        data.extend(&chunk[..n]);
    }
}

fn read_body(stream: &mut TcpStream, mut body: Vec<u8>, length: usize) -> Result<Vec<u8>> {
    if length > BODY || body.len() > length {
        bail!("bad length");
    }
    let missing = (length - body.len()) as u64;
    stream.take(missing).read_to_end(&mut body)?;
    if body.len() != length {
        bail!("cut short");
    }
    Ok(body)
}

fn header<'a>(headers: &[httparse::Header<'a>], name: &str) -> Result<&'a str> {
    let mut found = headers.iter().filter(|h| h.name.eq_ignore_ascii_case(name));
    match (found.next(), found.next()) {
        (Some(h), None) => Ok(std::str::from_utf8(h.value)?),
        _ => bail!("needs one header {name}"),
    }
}

/// Answer runners until the process ends.
pub fn serve(listener: TcpListener, secret: Secret, board: Arc<Board>, repo: Repo) {
    let shared = Arc::new((secret, board, repo));
    // Counts the clones held by connections.
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            std::thread::sleep(Duration::from_millis(50)); // out of file descriptors
            continue;
        };
        if Arc::strong_count(&shared) > CONNECTIONS {
            continue;
        }
        let shared = shared.clone();
        std::thread::spawn(move || {
            let (secret, board, repo) = &*shared;
            // A client that sends nonsense or hangs up is its own problem.
            let _ = answer(stream, secret, board, repo);
        });
    }
}

fn answer(mut stream: TcpStream, secret: &Secret, board: &Board, repo: &Repo) -> Result<()> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let (head, rest) = read_head(&mut stream)?;
    let mut headers = [httparse::EMPTY_HEADER; 16];
    let mut request = httparse::Request::new(&mut headers);
    request.parse(&head)?;
    let method = request.method.context("no method")?;
    let path = request.path.context("no path")?;
    let nonce = header(request.headers, "obs-nonce")?;
    let length = header(request.headers, "content-length")?;
    let signature = header(request.headers, "obs-signature")?;
    // The path of a receipt holds the hash of the body, so this covers the body too.
    let expected = secret.sign(&["request", method, path, nonce, length].map(str::as_bytes));
    let (status, body) = if !same(signature, &expected) {
        (403, b"wrong signature".to_vec())
    } else {
        let body = read_body(&mut stream, rest, length.parse()?)?;
        handle(method, path, &body, board, repo)
    };
    let signature = sign_answer(secret, nonce, status, &body);
    write!(
        stream,
        "HTTP/1.1 {status} -\r\nConnection: close\r\nContent-Length: {}\r\nObs-Signature: {signature}\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)?;
    Ok(())
}

fn handle(method: &str, path: &str, body: &[u8], board: &Board, repo: &Repo) -> (u16, Vec<u8>) {
    if let ("POST", Some(env_id), []) = (method, path.strip_prefix("/lease?env="), body) {
        return match board.lease(env_id) {
            Ok(None) => (204, vec![]),
            Ok(Some((lease, job, lease_for))) => {
                let leased = Leased {
                    lease,
                    deadline_s: lease_for.as_secs(),
                    job: Job::clone(&job),
                };
                println!(
                    "lease {lease}: {} to a runner for {} s",
                    job.target,
                    lease_for.as_secs()
                );
                step("leased");
                match serde_json::to_vec(&leased) {
                    Ok(body) => (200, body),
                    Err(e) => (500, e.to_string().into()),
                }
            }
            Err(env_id) => (409, format!("the gate's environment is {env_id}").into()),
        };
    }
    let put = path.strip_prefix("/receipts/").filter(|_| method == "PUT");
    let Some((id, lease)) = put.and_then(|p| p.split_once("?lease=")) else {
        return (404, b"no such thing".to_vec());
    };
    match accept(id, lease, body, board, repo) {
        Ok(()) => (200, vec![]),
        Err((status, why)) => {
            eprintln!("obs: refused a receipt: {why}");
            (status, why.into())
        }
    }
}

fn accept(
    id: &str,
    lease: &str,
    body: &[u8],
    board: &Board,
    repo: &Repo,
) -> Result<(), (u16, String)> {
    let bad = |why: &str| (400, why.to_string());
    if crate::sha256(body) != id {
        return Err(bad("the id is not the hash of the receipt"));
    }
    let lease = lease.parse().map_err(|_| bad("bad lease"))?;
    let receipt: Receipt = serde_json::from_slice(body).map_err(|e| bad(&e.to_string()))?;
    // Stored under the same id only if it is written the way we write it.
    if store::id(&receipt).ok().as_deref() != Some(id) {
        return Err(bad("not in the usual form"));
    }
    board.accepts(lease, id, &receipt).map_err(|e| match e {
        Refused::UnknownLease => (404, "unknown lease".to_string()),
        Refused::Mismatch(what) => (409, format!("does not fit its lease: {what}")),
    })?;
    store::save(repo, &receipt).map_err(|e| (500, format!("{e:#}")))?;
    step("received");
    println!(
        "lease {lease}: receipt {id}, {} exits {}",
        receipt.target, receipt.exit_code
    );
    board.finish(lease, id, &receipt);
    Ok(())
}

/// Takes jobs from a gate on this machine and does them one at a time.
pub struct Runner<'a> {
    /// Its `origin` is the gate's.
    pub repo: &'a Repo,
    pub env_dirs: Vec<PathBuf>,
    pub port: u16,
    pub secret: Secret,
    pub cancel: &'a AtomicBool,
}

impl Runner<'_> {
    /// Until `cancel`.
    pub fn run(&self) -> Result<()> {
        let mut env = Env::scan(&self.env_dirs)?;
        let mut tree = Tree::default();
        let mut said = String::new();
        let mut say = |what: String| {
            if what != said {
                eprintln!("obs: {what}");
                said = what;
            }
        };
        while !self.cancel.load(Ordering::Relaxed) {
            match self.ask("POST", &format!("/lease?env={}", env.id), b"") {
                Ok((200, body)) => {
                    let leased: Leased = serde_json::from_slice(&body)?;
                    match self.work(&leased, &mut env, &mut tree) {
                        Ok(()) => continue,
                        Err(e) => say(format!("{}: {e:#}", leased.job.target)),
                    }
                }
                Ok((204, _)) => {}
                Ok((status, why)) => {
                    say(format!(
                        "no job: {status} {}",
                        String::from_utf8_lossy(&why)
                    ));
                    env = Env::scan(&self.env_dirs)?; // packages may have been updated
                }
                Err(e) => say(format!("{e:#}")),
            }
            std::thread::sleep(PAUSE);
        }
        Ok(())
    }

    /// If this fails, the lease runs out and someone else gets the job.
    fn work(&self, leased: &Leased, env: &mut Env, tree: &mut Tree) -> Result<()> {
        let job = &leased.job;
        if tree.oid != job.tree {
            *tree = tree_of(self.repo, job)?;
            // As often as the gate itself: once per tested tree.
            *env = Env::scan(&self.env_dirs)?;
        }
        if env.id != job.env_id {
            bail!("the environment changed");
        }
        let receipt = record(&Request {
            repo: self.repo,
            tree,
            env,
            target: &job.target,
            command: &job.command,
            timeout: Duration::from_secs(job.timeout_s),
            cancel: self.cancel,
        })?;
        let body = store::json(&receipt)?;
        let path = format!("/receipts/{}?lease={}", crate::sha256(&body), leased.lease);
        let mut problem = String::new();
        for _ in 0..DELIVERIES {
            // Checked first: a run that we interrupted has no result.
            if self.cancel.load(Ordering::Relaxed) {
                bail!("interrupted");
            }
            match self.ask("PUT", &path, &body) {
                Ok((200, _)) => return Ok(()),
                Ok((500.., why)) => problem = String::from_utf8_lossy(&why).into_owned(),
                Ok((_, why)) => bail!("refused: {}", String::from_utf8_lossy(&why)),
                Err(e) => problem = format!("{e:#}"),
            }
            std::thread::sleep(PAUSE);
        }
        bail!("receipt not delivered: {problem}")
    }

    fn ask(&self, method: &str, path: &str, body: &[u8]) -> Result<(u16, Vec<u8>)> {
        let to = (Ipv4Addr::LOCALHOST, self.port);
        let mut stream = TcpStream::connect(to).context("reach the gate")?;
        stream.set_read_timeout(Some(3 * IO_TIMEOUT))?;
        stream.set_write_timeout(Some(IO_TIMEOUT))?;
        let mut nonce = [0; 16];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut nonce)?;
        let nonce: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
        let length = body.len().to_string();
        let parts = ["request", method, path, &nonce, &length];
        let signature = self.secret.sign(&parts.map(str::as_bytes));
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Content-Length: {length}\r\nObs-Nonce: {nonce}\r\nObs-Signature: {signature}\r\n\r\n"
        )?;
        stream.write_all(body)?;
        let (head, rest) = read_head(&mut stream)?;
        let mut headers = [httparse::EMPTY_HEADER; 16];
        let mut response = httparse::Response::new(&mut headers);
        response.parse(&head)?;
        let status = response.code.context("no status")?;
        let length = header(response.headers, "content-length")?.parse()?;
        let signature = header(response.headers, "obs-signature")?;
        let body = read_body(&mut stream, rest, length)?;
        if !same(signature, &sign_answer(&self.secret, &nonce, status, &body)) {
            bail!("the answer is not signed with our secret");
        }
        Ok((status, body))
    }
}

/// The tree under test exists only in the gate's clone, but anyone can merge the same two commits.
fn tree_of(repo: &Repo, job: &Job) -> Result<Tree> {
    if let Ok(tree) = Tree::load(repo, &job.tree) {
        return Ok(tree);
    }
    let queued = job.number.map(|n| format!("{QUEUE}{n}"));
    let mut fetch = vec![
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        REMOTE,
        MAIN,
    ];
    fetch.extend(queued.as_deref());
    remote(repo, &fetch)?;
    let tree = match merge_tree(repo, &job.main, &job.change)? {
        Ok(tree) if tree == job.tree => tree,
        _ => bail!("merging here does not give the gate's tree (another git version?)"),
    };
    Tree::load(repo, &tree)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lease::Next;
    use crate::lease::tests::{job, receipt};

    #[test]
    fn hmac_matches_rfc_4231() {
        let hmac = |key: &[u8], message: &str| Secret(key.into()).hmac(message.as_bytes());
        assert_eq!(
            hmac(b"Jefe", "what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            hmac(
                &[0xaa; 131],
                "Test Using Larger Than Block-Size Key - Hash Key First"
            ),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
        let secret = Secret(b"Jefe".to_vec());
        assert_ne!(secret.sign(&[b"a", b"bc"]), secret.sign(&[b"ab", b"c"]));
    }

    /// A gate's server with one job on its board, and a runner that knows `secret`.
    struct World {
        dir: PathBuf,
        board: Arc<Board>,
        port: u16,
    }

    impl World {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("obs-remote-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let board = Arc::new(Board::default());
            board.start(vec![(job("a"), Duration::from_secs(60))], true);
            let (served, repo) = (board.clone(), Self::repo(&dir));
            std::thread::spawn(move || serve(listener, Secret(vec![7; 32]), served, repo));
            Self { dir, board, port }
        }

        fn repo(dir: &Path) -> Repo {
            let meta = dir.metadata().unwrap();
            Repo {
                root: dir.into(),
                common_dir: dir.into(),
                uid: meta.uid(),
                gid: meta.gid(),
            }
        }

        fn ask(&self, secret: u8, method: &str, path: &str, body: &[u8]) -> Result<(u16, Vec<u8>)> {
            Runner {
                repo: &Self::repo(&self.dir),
                env_dirs: vec![],
                port: self.port,
                secret: Secret(vec![secret; 32]),
                cancel: &AtomicBool::new(false),
            }
            .ask(method, path, body)
        }

        fn put(&self, lease: u64, r: &Receipt) -> u16 {
            let body = store::json(r).unwrap();
            let path = format!("/receipts/{}?lease={lease}", crate::sha256(&body));
            self.ask(7, "PUT", &path, &body).unwrap().0
        }

        fn stored(&self) -> usize {
            store::load(&Self::repo(&self.dir), "a").unwrap().len()
        }
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn a_receipt_counts_once_and_repeats_are_welcome() {
        let w = World::new("once");
        let (status, body) = w.ask(7, "POST", "/lease?env=e", b"").unwrap();
        let leased: Leased = serde_json::from_slice(&body).unwrap();
        assert_eq!((status, leased.deadline_s), (200, 60));
        assert_eq!(leased.job, job("a"));
        assert_eq!(w.ask(7, "POST", "/lease?env=e", b"").unwrap().0, 204);
        assert_eq!(w.ask(7, "POST", "/lease?env=f", b"").unwrap().0, 409);
        let failed = receipt(&job("a"), 1);
        assert_eq!(
            [w.put(leased.lease, &failed), w.put(leased.lease, &failed)],
            [200, 200]
        );
        assert_eq!(w.stored(), 1);
        assert_eq!(w.board.end()[0].failures, [1]);
        // Late: the round is over, but the receipt is kept.
        assert_eq!(w.put(leased.lease, &failed), 200);
    }

    #[test]
    fn forged_and_wrong_receipts_are_refused() {
        let w = World::new("forged");
        let good = receipt(&job("a"), 0);
        let body = store::json(&good).unwrap();
        let path = |id: &str, lease: u64| format!("/receipts/{id}?lease={lease}");
        let id = crate::sha256(&body);
        // Without the secret there is no lease, no receipt, and no answer worth believing.
        assert!(w.ask(8, "POST", "/lease?env=e", b"").is_err());
        let Ok(Next::Run(lease, _)) = w.board.next(|| Ok::<_, ()>(())) else {
            panic!("no job");
        };
        assert!(w.ask(8, "PUT", &path(&id, lease), &body).is_err());
        assert_eq!(w.put(lease + 1, &good), 404);
        assert_eq!(w.put(lease, &receipt(&job("b"), 0)), 409);
        let ask = |id: &str, body: &[u8]| w.ask(7, "PUT", &path(id, lease), body).unwrap().0;
        assert_eq!(ask(&crate::sha256(b"x"), &body), 400);
        assert_eq!(ask(&crate::sha256(b"{}"), b"{}"), 400);
        // The same receipt, written differently, would get a second id.
        let compact = serde_json::to_vec(&good).unwrap();
        assert_eq!(ask(&crate::sha256(&compact), &compact), 400);
        assert_eq!(w.ask(7, "GET", "/", b"").unwrap().0, 404);
        assert_eq!(w.stored(), 0);
        assert_eq!(w.put(lease, &good), 200);
        assert_eq!(w.stored(), 1);
    }

    #[test]
    fn unsigned_and_oversized_requests_get_nothing() {
        let w = World::new("unsigned");
        let send = |request: &str| {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, w.port)).unwrap();
            let _ = stream.write_all(request.as_bytes());
            let mut answer = String::new();
            let _ = stream.read_to_string(&mut answer);
            answer
        };
        let head = "PUT /receipts/x?lease=1 HTTP/1.1\r\nContent-Length: 99999999999\r\n";
        assert_eq!(send(&format!("{head}\r\n")), "");
        let answer = send(&format!("{head}Obs-Nonce: 1\r\nObs-Signature: 2\r\n\r\n"));
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
        assert_eq!(send(&format!("GET /{} HTTP/1.1\r\n", "x".repeat(HEAD))), "");
        assert!(
            w.ask(7, "PUT", "/receipts/x?lease=1", &vec![b'x'; BODY + 1])
                .is_err()
        );
        assert_eq!(w.ask(7, "POST", "/lease?env=e", b"").unwrap().0, 200);
    }
}
