//! Best-effort Herdr server incarnation probe (spec §4.3.1).
use crate::model::Incarnation;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(2);

/// Run `program args` with a deadline; stdout on success exit, `None` on any failure.
fn run(program: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + SUBPROCESS_TIMEOUT;
    let mut delay = Duration::from_millis(1);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let out = reader.join().ok()?;
    // lsof exits 1 with empty output when nothing matches; treat any exit with output as usable.
    (status.success() || !out.is_empty()).then_some(out)
}

/// Parse one line of `ps -o pid=,lstart=,command=` into `(pid, lstart, command)`.
fn parse_ps_line(line: &str) -> Option<(u32, String, &str)> {
    let trimmed = line.trim_start();
    let pid_end = trimmed.find(char::is_whitespace)?;
    let pid = trimmed[..pid_end].parse::<u32>().ok()?;
    let rest = trimmed[pid_end..].trim_start();
    // `lstart` is 5 whitespace-separated fields: Day Mon DD HH:MM:SS YYYY.
    let mut end = 0;
    let mut in_word = false;
    let mut words = 0;
    for (idx, ch) in rest.char_indices() {
        if ch.is_whitespace() {
            if in_word {
                words += 1;
                in_word = false;
                if words == 5 {
                    end = idx;
                    break;
                }
            }
        } else {
            in_word = true;
        }
    }
    if words < 5 {
        return None;
    }
    let lstart = rest[..end].trim().to_owned();
    let cmd = rest[end..].trim_start();
    Some((pid, lstart, cmd))
}

/// Server pid = the pid from `lsof -t <socket>` whose `ps` command contains "herdr" and "server"
/// (excluding our own pid); start time = `lstart` trimmed from the same `ps` call. Each subprocess has a
/// 2 s timeout; any failure leaves the field `None`.
pub fn probe(socket: &Path, generation: u64) -> Incarnation {
    let mut inc = Incarnation {
        generation,
        server_pid: None,
        server_started: None,
    };
    let Some(sock) = socket.to_str() else {
        return inc;
    };
    let Some(pids_raw) = run("/usr/sbin/lsof", &["-t", sock]) else {
        return inc;
    };
    let me = std::process::id();
    let pids: Vec<String> = pids_raw
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .filter(|p| *p != me)
        .map(|p| p.to_string())
        .collect();
    if pids.is_empty() {
        return inc;
    }
    let pid_arg = pids.join(",");
    let Some(ps_out) = run("/bin/ps", &["-o", "pid=,lstart=,command=", "-p", &pid_arg]) else {
        return inc;
    };
    for line in ps_out.lines() {
        let Some((pid, lstart, cmd)) = parse_ps_line(line) else {
            continue;
        };
        if cmd.contains("herdr") && cmd.contains("server") {
            inc.server_pid = Some(pid);
            inc.server_started = (!lstart.is_empty()).then_some(lstart);
            break;
        }
    }
    inc
}
