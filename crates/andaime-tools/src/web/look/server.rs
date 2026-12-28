//! The server whose pages `look` shows: the agent's own, or a static one of ours. It runs like a
//! `shell` command does, as the agent's user in its sandbox, for as long as the pages are looked
//! at, and not a moment longer.

use crate::ToolCtx;
use crate::error::ToolError;
use std::path::Path;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;
use url::Url;

/// How long a server is waited for while it goes on printing: many build the project first.
const START: Duration = Duration::from_secs(240);
/// How long one that prints nothing new is waited for.
pub(super) const QUIET: Duration = Duration::from_secs(90);
/// What its start leaves of the call for looking at the pages.
const VIEWING: Duration = Duration::from_secs(100);
/// The most of a server's output shown, in characters.
const SAID: usize = 2000;
/// Serves a folder as a static host would.
const STATIC_PY: &str = include_str!("static.py");
/// Runs a server's command and says when its port answers.
const START_SH: &str = include_str!("start.sh");

/// A server to run.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Server {
    /// What to run, with bash.
    script: String,
    /// Starts the lines in which `script` says how the server is.
    mark: String,
}

impl Server {
    /// The folder it is run in, as a static site.
    pub(super) fn of_folder(mark: &str) -> Self {
        // The system's own Python, and nothing of the folder's: it may hold a `socket.py`.
        let script = format!(
            "python=/usr/bin/python3\n[ -x \"$python\" ] || python=python3\nexec \"$python\" -I -c {} {mark}",
            quoted(STATIC_PY)
        );
        Self { script, mark: mark.to_owned() }
    }

    /// `command`, which is to listen on `port`.
    pub(super) fn of_command(command: &str, port: u16, mark: &str) -> Self {
        let script = START_SH.replace("@PORT@", &port.to_string()).replace("@MARK@", mark);
        Self { script: script.replace("@START@", &quoted(command)), mark: mark.to_owned() }
    }
}

/// `text` as one word of a shell command.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Why there was no server to look at.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Down {
    /// Its command failed before anything answered on its port.
    Exited {
        code: i32,
        said: String,
    },
    /// Nothing answered `within` this time: see [`gives_up`].
    Silent {
        within: Duration,
        said: String,
    },
    /// It could not be run here, or what it left could not be cleaned up.
    Host(String),
    Cancelled,
}

/// What was seen while the server ran, and what it said meanwhile.
#[derive(Debug)]
pub(super) struct Served<T> {
    pub(super) seen: T,
    /// The end of its output.
    pub(super) said: String,
    /// Its exit code, when it stopped by itself before everything was seen.
    pub(super) stopped: Option<i32>,
}

/// How the server is, as its script says.
#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    Starting,
    Up(Url),
    Exited(i32),
    /// The script itself is gone.
    Gone(String),
}

/// The server's output as it arrives: its end is kept, and the script's own lines are taken out.
#[derive(Debug, Default)]
struct Log {
    mark: String,
    line: String,
    lines: std::collections::VecDeque<String>,
}

impl Log {
    fn new(mark: &str) -> Self {
        Self { mark: mark.to_owned(), ..Self::default() }
    }

    /// Takes in `chunk` and returns what its whole lines say about the server.
    fn push(&mut self, chunk: &str) -> Option<State> {
        let mut news = None;
        for piece in chunk.split_inclusive('\n') {
            self.line.push_str(piece);
            if !piece.ends_with('\n') {
                // A program that never ends its line fills no more memory than it is shown.
                if self.line.len() > 8 * SAID {
                    self.end_line();
                }
                continue;
            }
            match self.line.trim_end().strip_prefix(self.mark.as_str()).map(str::trim) {
                Some(said) => {
                    news = state(said).or(news);
                    self.line.clear();
                }
                None => self.end_line(),
            }
        }
        news
    }

    fn end_line(&mut self) {
        let line = std::mem::take(&mut self.line);
        let line = line.trim_end();
        if !line.is_empty() {
            self.lines.push_back(line.chars().take(400).collect());
            if self.lines.len() > 40 {
                self.lines.pop_front();
            }
        }
    }

    /// The last lines, at most [`SAID`] characters of them.
    fn said(&self) -> String {
        let mut kept: Vec<&str> = Vec::new();
        let mut room = SAID;
        for line in std::iter::once(self.line.trim_end()).chain(self.lines.iter().rev().map(String::as_str)) {
            if line.is_empty() {
                continue;
            }
            let size = line.chars().count() + 1;
            if size > room {
                break;
            }
            room -= size;
            kept.push(line);
        }
        kept.reverse();
        kept.join("\n")
    }
}

/// `up <address> <port>` or `exit <code>`.
fn state(said: &str) -> Option<State> {
    let mut words = said.split(' ');
    match (words.next()?, words.next()?, words.next()) {
        ("up", host, Some(port)) => {
            let host = if host.contains(':') { format!("[{host}]") } else { host.to_owned() };
            Url::parse(&format!("http://{host}:{port}/")).ok().map(State::Up)
        }
        ("exit", code, None) => code.parse().ok().map(State::Exited),
        _ => None,
    }
}

/// Waits until it makes no more sense to wait for a server: it printed nothing for [`QUIET`], or `longest`
/// passed. `heard` tells when it printed last, and its sender must outlive this.
#[cfg_attr(not(unix), allow(dead_code))]
async fn gives_up(mut heard: watch::Receiver<Instant>, longest: Duration) {
    let end = Instant::now() + longest;
    loop {
        let last = *heard.borrow_and_update();
        tokio::select! {
            () = tokio::time::sleep_until((last + QUIET).min(end)) => return,
            Ok(()) = heard.changed() => {}
        }
    }
}

/// Runs `server` in `dir`, hands its address to `show` once it answers, and stops it when `show`
/// is done. `limit` bounds the whole; `show` ends by itself when the call is cancelled.
///
/// # Errors
/// Commands cannot run on this system. Whatever is wrong with the server is a [`Down`].
#[cfg(unix)]
pub(super) async fn serve<T>(
    server: &Server,
    dir: &Path,
    limit: Duration,
    ctx: &ToolCtx,
    show: impl AsyncFnOnce(Url) -> T,
) -> Result<Result<Served<T>, Down>, ToolError> {
    use crate::capture::HeadTail;
    use crate::ctx::OutputSink;
    use crate::process;
    use std::sync::{Mutex, PoisonError};
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    let (command, remote) = if let Some(host) = &ctx.shell_host {
        match host.prepare(&server.script, dir).await {
            Ok(prepared) => (prepared.command, prepared.remote),
            Err(e) => return Ok(Err(Down::Host(e))),
        }
    } else {
        let mut command = process::local_command(&server.script, dir);
        command.envs(ctx.env.iter().map(|(name, value)| (name, value)));
        (command, None)
    };
    let (tx, mut rx) = mpsc::channel(64);
    // Not the call's own token: a cancelled call ends its browser first, then this.
    let stop = CancellationToken::new();
    let own = ToolCtx { output: Some(OutputSink::new(tx)), cancel: stop.clone(), ..ctx.clone() };
    let log = Mutex::new(Log::new(&server.mark));
    let (news, mut state) = watch::channel(State::Starting);
    let began = Instant::now();
    let (prints, heard) = watch::channel(began);

    let running = async {
        let own = own;
        let ran = process::run(command, remote, limit, HeadTail::new(1024), &own).await;
        let _ = news.send(State::Gone(match &ran {
            Ok(_) => "it was stopped".to_owned(),
            Err(e) => e.to_string(),
        }));
        ran
    };
    let listening = async {
        while let Some(chunk) = rx.recv().await {
            prints.send_replace(Instant::now());
            let said = log.lock().unwrap_or_else(PoisonError::into_inner).push(&chunk);
            if let Some(said) = said {
                let _ = news.send(said);
            }
        }
    };
    let said = || log.lock().unwrap_or_else(PoisonError::into_inner).said();
    let showing = async {
        let up = tokio::select! {
            up = state.wait_for(|s| *s != State::Starting) => up.map(|s| s.clone()).ok(),
            () = gives_up(heard, START.min(limit.saturating_sub(VIEWING)).max(QUIET)) => Some(State::Starting),
            () = ctx.cancel.cancelled() => None,
        };
        let shown = match up {
            Some(State::Up(url)) => {
                let seen = show(url).await;
                let stopped = if let State::Exited(code) = *state.borrow() { Some(code) } else { None };
                Ok(Served { seen, said: said(), stopped })
            }
            Some(State::Starting) => Err(Down::Silent { within: began.elapsed(), said: said() }),
            Some(State::Exited(code)) => Err(Down::Exited { code, said: said() }),
            Some(State::Gone(why)) => Err(Down::Host(format!("the server could not be run: {why}"))),
            None => Err(Down::Cancelled),
        };
        stop.cancel();
        shown
    };
    let (ran, (), shown) = tokio::join!(running, listening, showing);
    // Like a `shell` call's: when what ran may still run, the call is no success.
    Ok(match ran.map(|done| done.cleanup_failed) {
        Ok(Some(problem)) => Err(Down::Host(problem)),
        _ => shown,
    })
}

/// Commands run on Unix only.
#[cfg(not(unix))]
#[expect(clippy::unused_async, reason = "the same signature as where commands run")]
pub(super) async fn serve<T>(
    _server: &Server,
    _dir: &Path,
    _limit: Duration,
    _ctx: &ToolCtx,
    _show: impl AsyncFnOnce(Url) -> T,
) -> Result<Result<Served<T>, Down>, ToolError> {
    Err(ToolError::ShellUnsupported(std::env::consts::OS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scripts_lines_are_news_and_the_servers_are_kept() {
        let mut log = Log::new("mark-1");
        assert_eq!(log.push("compiling\nready in 3"), None);
        assert_eq!(log.push(" s\n\nmark-1 up 127.0.0.1 41"), None, "half a line says nothing yet");
        let up = Url::parse("http://127.0.0.1:4173/").unwrap();
        assert_eq!(log.push("73\nGET /\n"), Some(State::Up(up)));
        assert_eq!(log.push("mark-1 up ::1 80\n"), Some(State::Up(Url::parse("http://[::1]/").unwrap())));
        assert_eq!(log.push("mark-1 exit 7\n"), Some(State::Exited(7)));
        assert_eq!(log.push("mark-1 what is this\nlast words"), None);
        assert_eq!(log.said(), "compiling\nready in 3 s\nGET /\nlast words");
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_is_waited_for_as_long_as_it_prints() {
        let secs = Duration::from_secs;
        let (prints, heard) = watch::channel(Instant::now());
        let began = Instant::now();
        gives_up(heard.clone(), secs(240)).await;
        assert_eq!(began.elapsed(), QUIET, "it said nothing at all");

        // It builds first, and says so now and then.
        prints.send_replace(Instant::now());
        let began = Instant::now();
        let building = async {
            for _ in 0..2 {
                tokio::time::sleep(secs(60)).await;
                prints.send_replace(Instant::now());
            }
        };
        tokio::join!(building, gives_up(heard.clone(), secs(240)));
        assert_eq!(began.elapsed(), secs(120) + QUIET);

        // One that never stops talking is not waited for for ever.
        prints.send_replace(Instant::now());
        let began = Instant::now();
        let talking = async {
            for _ in 0..30 {
                tokio::time::sleep(secs(10)).await;
                prints.send_replace(Instant::now());
            }
        };
        tokio::select! {
            () = talking => panic!("it was waited for all the time"),
            () = gives_up(heard, secs(240)) => {}
        }
        assert_eq!(began.elapsed(), secs(240));
    }

    #[test]
    fn only_the_end_of_a_long_output_is_kept() {
        let mut log = Log::new("m");
        for n in 0..500 {
            log.push(&format!("line {n} {}\n", "x".repeat(90)));
        }
        let said = log.said();
        assert!(said.chars().count() <= SAID && said.starts_with("line 4") && said.contains("line 499 "), "{said}");
        log.push(&"y".repeat(100_000));
        assert!(log.line.len() <= 100_000 && log.said().chars().count() <= SAID);
    }

    #[test]
    fn a_command_is_one_word_of_the_script_whatever_it_holds() {
        let server = Server::of_command("echo 'it''s @PORT@' && npm run dev", 5173, "m-1");
        assert!(
            server.script.contains(r"bash -c 'echo '\''it'\'''\''s @PORT@'\'' && npm run dev' <"),
            "{}",
            server.script
        );
        assert!(server.script.contains("port=5173\n") && server.script.contains("'m-1' \"$stopped\""));
        assert!(Server::of_folder("m-1").script.ends_with("' m-1"));
    }

    #[cfg(unix)]
    mod run {
        use super::*;
        use crate::testutil::ctx_in;
        use std::io::{Read as _, Write as _};

        fn get(url: &Url, path: &str) -> String {
            let mut s = std::net::TcpStream::connect(url.socket_addrs(|| None).unwrap()[0]).unwrap();
            write!(s, "GET {path} HTTP/1.0\r\n\r\n").unwrap();
            let mut answer = String::new();
            s.read_to_string(&mut answer).unwrap();
            answer
        }

        #[tokio::test]
        async fn a_folder_is_served_with_clean_addresses_and_is_gone_afterwards() {
            let dir = tempfile::tempdir().unwrap();
            for (name, text) in [("index.html", "home"), ("about.html", "about"), ("404.html", "lost"), ("a.mjs", "1")]
            {
                std::fs::write(dir.path().join(name), text).unwrap();
            }
            std::fs::create_dir(dir.path().join("empty")).unwrap();
            std::fs::write(dir.path().join("socket.py"), "raise SystemExit(9)").unwrap();
            let ctx = ctx_in(dir.path(), &[]);
            let server = Server::of_folder("m-2");
            let served = serve(&server, dir.path(), Duration::from_secs(30), &ctx, async |url| {
                let ask = |path: &str| get(&url, path);
                (url.clone(), ["/", "/about", "/about?x=1", "/nope", "/empty/", "/a.mjs"].map(ask))
            });
            let (url, [home, about, query, nope, empty, module]) = served.await.unwrap().unwrap().seen;
            assert!(home.contains("200") && home.ends_with("home"));
            assert!(about.contains("200") && about.ends_with("about") && query.ends_with("about"));
            assert!(nope.contains(" 404 ") && nope.ends_with("lost"), "{nope}");
            assert!(empty.contains(" 404 "), "a folder is never listed: {empty}");
            assert!(module.contains("text/javascript"));
            assert!(std::net::TcpStream::connect(url.socket_addrs(|| None).unwrap()[0]).is_err(), "it is gone");
        }

        #[tokio::test]
        async fn a_server_that_fails_or_stops_says_what_it_said() {
            let dir = tempfile::tempdir().unwrap();
            let ctx = ctx_in(dir.path(), &[]);
            let limit = Duration::from_secs(30);
            let server = Server::of_command("echo no such script: serve >&2; exit 3", 45_871, "m-3");
            let down = serve(&server, dir.path(), limit, &ctx, async |_| ()).await.unwrap().unwrap_err();
            assert_eq!(down, Down::Exited { code: 3, said: "no such script: serve".into() });

            let brief = "timeout 2 python3 -m http.server $PORT --bind 127.0.0.1 2>/dev/null; echo bye; exit 4";
            let server = Server::of_command(brief, 45_872, "m-4");
            let served =
                serve(&server, dir.path(), limit, &ctx, async |_| tokio::time::sleep(Duration::from_secs(3)).await);
            let served = served.await.unwrap().unwrap();
            assert_eq!((served.stopped, served.said.as_str()), (Some(4), "bye"));
        }

        #[tokio::test]
        async fn a_cancelled_call_stops_a_server_that_never_comes_up() {
            let dir = tempfile::tempdir().unwrap();
            let ctx = ctx_in(dir.path(), &[]);
            let cancel = ctx.cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                cancel.cancel();
            });
            let server = Server::of_command("echo waiting; sleep 600", 45_873, "m-5");
            let down = serve(&server, dir.path(), Duration::from_secs(30), &ctx, async |_| ()).await.unwrap();
            assert_eq!(down.unwrap_err(), Down::Cancelled);
        }
    }
}
