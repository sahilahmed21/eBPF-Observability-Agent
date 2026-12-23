use anyhow::{Context as _, Result, bail};
use obs::audit::{Outcome, audit};
use obs::env::Env;
use obs::gate::{Gate, Outcome as Merge, Sandbox, submit};
use obs::git::{Repo, Tree};
use obs::lease::Board;
use obs::receipt::{Kind, Receipt, Status, Verdict, check};
use obs::record::{Request, record};
use obs::remote::{Runner, Secret, serve};
use obs::store;
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const USAGE: &str = "usage:
  obs record --target T [--env DIR]... [--timeout SECONDS] -- CMD...
  obs check  [--target T] --tree REF [--env DIR]... [-- CMD...]
  obs audit  RECEIPT [--env DIR]... [--timeout SECONDS]
  obs submit BRANCH
  obs gate   --list SHELL-CMD [--env DIR]... [--timeout SECONDS] [--listen PORT --secret-file FILE]
             [--full [--tree REF]] -- CMD... (with {} for the target)
  obs runner --connect PORT --secret-file FILE [--env DIR]...";

/// Exit code when `obs` itself failed, so it cannot be taken for the command's.
const FAILED: u8 = 125;

static CANCEL: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    CANCEL.store(true, Ordering::Relaxed);
}

#[derive(Default)]
struct Args {
    target: Option<String>,
    tree: Option<String>,
    list: Option<String>,
    full: bool,
    listen: Option<u16>,
    connect: Option<u16>,
    secret_file: Option<PathBuf>,
    /// Receipt or branch.
    name: Option<String>,
    env: Vec<PathBuf>,
    timeout: Option<u64>,
    command: Vec<String>,
}

fn parse(args: impl IntoIterator<Item = String>) -> Result<Args> {
    let mut args = args.into_iter();
    let mut out = Args::default();
    while let Some(flag) = args.next() {
        if flag == "--" {
            out.command = args.collect();
            break;
        }
        let mut value = || args.next().with_context(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--target" => out.target = Some(value()?),
            "--tree" => out.tree = Some(value()?),
            "--list" => out.list = Some(value()?),
            "--full" => out.full = true,
            "--listen" => out.listen = Some(value()?.parse().context("--listen")?),
            "--connect" => out.connect = Some(value()?.parse().context("--connect")?),
            "--secret-file" => out.secret_file = Some(value()?.into()),
            "--env" => out.env.push(std::path::absolute(value()?)?),
            "--timeout" => out.timeout = Some(value()?.parse().context("--timeout")?),
            _ if !flag.starts_with('-') && out.name.is_none() => out.name = Some(flag),
            _ => bail!("unknown argument {flag}\n{USAGE}"),
        }
    }
    Ok(out)
}

/// An expired listing is about a file that came or went. Its name needs the recorded tree, which git
/// may have removed; the folder is right too.
fn changed_file(repo: &Repo, receipt: &Receipt, tree: &Tree, path: &str) -> Option<String> {
    let input = receipt.inputs.iter().find(|i| i.path == path)?;
    if input.kind != Kind::Names {
        return None;
    }
    let recorded = Tree::load(repo, &receipt.tree).ok()?;
    recorded.changed_name(tree, path).map(String::from)
}

fn stop_on_signals() {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        let handler = on_signal as extern "C" fn(libc::c_int);
        unsafe { libc::signal(signal, handler as libc::sighandler_t) };
    }
}

fn run() -> Result<ExitCode> {
    let mut args = std::env::args();
    let command = args.nth(1).unwrap_or_default();
    let args = parse(args)?;
    if args.name.is_some() != matches!(&command[..], "audit" | "submit")
        || args.list.is_some() != (command == "gate")
        || args.connect.is_some() != (command == "runner")
        || args.secret_file.is_some() != (args.listen.is_some() || args.connect.is_some())
        || (args.full || args.listen.is_some()) && command != "gate"
    {
        bail!("{USAGE}");
    }
    let target = || args.target.as_deref().context(USAGE);
    let timeout = Duration::from_secs(args.timeout.unwrap_or(600));
    let repo = Repo::open(&std::env::current_dir()?)?;
    match command.as_str() {
        "record" => {
            if args.command.is_empty() || args.tree.is_some() {
                bail!("{USAGE}");
            }
            stop_on_signals();
            if !repo
                .git(&["status", "--porcelain", "--untracked-files=no"])?
                .is_empty()
            {
                eprintln!("obs: uncommitted changes are not tested, only HEAD is");
            }
            let receipt = record(&Request {
                repo: &repo,
                tree: &Tree::load(&repo, "HEAD")?,
                env: &Env::scan(&args.env)?,
                target: target()?,
                command: &args.command,
                timeout,
                cancel: &CANCEL,
            })?;
            let id = store::save(&repo, &receipt)?;
            let status = match &receipt.status {
                Status::Complete => "complete".to_string(),
                Status::Void(reason) => format!("void ({reason})"),
            };
            eprintln!(
                "obs: receipt {id} {status}, {} inputs",
                receipt.inputs.len()
            );
            Ok(ExitCode::from(receipt.exit_code as u8))
        }
        "check" => {
            let tree = Tree::load(&repo, args.tree.as_deref().context(USAGE)?)?;
            let env = Env::scan(&args.env)?;
            let command = (!args.command.is_empty()).then_some(&args.command[..]);
            let misses = store::misses(&repo)?;
            let answer = |target: &str| -> Result<(String, u8)> {
                let verdict = |r: Receipt| (check(&r, &tree, &env.id, command, &misses), r);
                let receipts = store::load(&repo, target)?.into_iter();
                let mut verdicts: Vec<_> = receipts.map(verdict).collect();
                // Any receipt may match (the tree can go back to an earlier state); if none does,
                // the newest says why.
                let valid = verdicts.iter().position(|v| v.0 == Verdict::Valid);
                if verdicts.is_empty() {
                    return Ok(("unknown (no receipt)".into(), 2));
                }
                let (verdict, receipt) = verdicts.swap_remove(valid.unwrap_or(0));
                Ok(match (verdict, receipt.exit_code) {
                    (Verdict::Valid, 0) => ("valid".into(), 0),
                    (Verdict::Valid, code) => (format!("valid (the command exits {code})"), 0),
                    (Verdict::Expired(what), _) => {
                        let file = changed_file(&repo, &receipt, &tree, &what).unwrap_or(what);
                        (format!("expired ({file})"), 1)
                    }
                    (Verdict::Unknown(why), _) => (format!("unknown ({why})"), 2),
                })
            };
            if let Some(target) = &args.target {
                let (text, code) = answer(target)?;
                println!("{text}");
                return Ok(ExitCode::from(code));
            }
            let mut worst = 0;
            for target in store::targets(&repo)? {
                let (text, code) = answer(&target)?;
                println!("{target}: {text}");
                worst = worst.max(code);
            }
            Ok(ExitCode::from(worst))
        }
        "audit" => {
            let id = args.name.as_deref().unwrap_or_default();
            if args.target.is_some() || args.tree.is_some() || !args.command.is_empty() {
                bail!("{USAGE}");
            }
            stop_on_signals();
            let receipt = store::find(&repo, id)?;
            let request = Request {
                repo: &repo,
                tree: &Tree::load(&repo, &receipt.tree)?,
                env: &Env::scan(&args.env)?,
                target: &receipt.target,
                command: &receipt.command,
                timeout,
                cancel: &CANCEL,
            };
            match audit(&request, &receipt)? {
                Outcome::Same => {
                    println!("same");
                    Ok(ExitCode::SUCCESS)
                }
                Outcome::Different(what) => {
                    store::save_miss(&repo, &receipt, id, &what)?;
                    println!("different ({what})");
                    Ok(ExitCode::from(1))
                }
            }
        }
        "submit" => {
            println!(
                "{}",
                submit(&repo, args.name.as_deref().unwrap_or_default())?
            );
            Ok(ExitCode::SUCCESS)
        }
        "gate" => {
            if args.command.is_empty() || args.target.is_some() || args.tree.is_some() && !args.full
            {
                bail!("{USAGE}");
            }
            stop_on_signals();
            store::check_private(&repo)?;
            let board = Arc::new(Board::default());
            if let Some(port) = args.listen {
                let secret = Secret::read(&args.secret_file.context(USAGE)?)?;
                let listener =
                    TcpListener::bind((Ipv4Addr::LOCALHOST, port)).context("--listen")?;
                println!("listening on {}", listener.local_addr()?);
                let (board, repo) = (board.clone(), Repo::open(&repo.root)?);
                std::thread::spawn(move || serve(listener, secret, board, repo));
            }
            let list = args.list.unwrap_or_default();
            let tests = Sandbox::new(&repo, args.env, list, args.command, timeout, &CANCEL);
            let mut gate = Gate::new(&repo, tests, board);
            if args.full {
                let failed = gate.full(args.tree.as_deref())?;
                return Ok(ExitCode::from((failed > 0) as u8));
            }
            while !CANCEL.load(Ordering::Relaxed) {
                match gate.advance() {
                    Ok(Some((number, Merge::Merged))) => println!("#{number} merged"),
                    Ok(Some((number, Merge::Rejected(why)))) => {
                        println!("#{number} rejected: {why}")
                    }
                    // Nothing to do, or nothing done: look again in a while.
                    other => {
                        if let Err(e) = other {
                            eprintln!("obs: {e:#}");
                        }
                        // A signal cuts the sleep short on some systems only, so keep it short.
                        for _ in 0..20 {
                            if !CANCEL.load(Ordering::Relaxed) {
                                std::thread::sleep(Duration::from_millis(100));
                            }
                        }
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        "runner" => {
            if args.target.is_some() || args.tree.is_some() || !args.command.is_empty() {
                bail!("{USAGE}");
            }
            stop_on_signals();
            let runner = Runner {
                repo: &repo,
                env_dirs: args.env,
                port: args.connect.context(USAGE)?,
                secret: Secret::read(&args.secret_file.context(USAGE)?)?,
                cancel: &CANCEL,
            };
            runner.run()?;
            Ok(ExitCode::SUCCESS)
        }
        _ => bail!("{USAGE}"),
    }
}

fn main() -> ExitCode {
    run().unwrap_or_else(|e| {
        eprintln!("obs: {e:#}");
        ExitCode::from(FAILED)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_after_the_dashes_belong_to_the_command() {
        let args = |s: &str| parse(s.split(' ').map(String::from));
        let a = args("--target t --env /e --timeout 5 -- sh --target x -- y").unwrap();
        assert_eq!(a.target.as_deref(), Some("t"));
        assert_eq!((a.env, a.timeout), (vec!["/e".into()], Some(5)));
        assert_eq!(a.command.join(" "), "sh --target x -- y");
        assert!(args("--target").is_err());
        assert_eq!(args("abc --env /e").unwrap().name.as_deref(), Some("abc"));
        assert!(args("--targets t").is_err() && args("a b").is_err());
    }
}
