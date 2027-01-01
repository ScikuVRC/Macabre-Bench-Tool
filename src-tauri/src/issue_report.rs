//! "Report Issue": builds a pre-filled GitHub "New issue" address from a failed run.
//!
//! Meridian sends nothing itself. It opens the address in the user's browser, and the user reads the
//! text there and decides whether to submit it. Names, secrets and the like are taken out first.

use regex::{Captures, Regex};
use serde::Deserialize;
use serde_json::{json, Value};
use std::process::Command;
use std::sync::LazyLock;
use tauri::Url;

const NEW_ISSUE: &str = "https://github.com/ScikuVRC/Macabre-Bench-Tool/issues/new";
/// Longest address. GitHub refuses requests above about 8 KB.
const MAX_URL: usize = 7000;
const MAX_LOG_LINES: usize = 60;
const MAX_LINE_CHARS: usize = 300;

/// What the page knows about the run. Everything is optional: a report can also be made without a run.
#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct Report {
    /// Why the run failed. Empty when nothing failed.
    reason: String,
    build: String,
    scene: String,
    kit: String,
    log: Vec<String>,
}

struct System {
    windows: String,
    memory: String,
    rights: String,
}

struct Issue {
    url: String,
    /// The whole cleaned log, for the clipboard.
    log: String,
    /// True when the address holds only the end of the log.
    shortened: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Failure {
    Watchdog,
    LostEvents,
    NoFrames,
    Access,
    Other,
}

impl Failure {
    /// Reads the kind of failure from the reason, or else from the newest log line that names one.
    fn find(reason: &str, log: &[String]) -> Self {
        std::iter::once(reason)
            .chain(log.iter().rev().take(MAX_LOG_LINES).map(String::as_str))
            .find_map(Self::of_line)
            .unwrap_or(Self::Other)
    }

    fn of_line(line: &str) -> Option<Self> {
        static KINDS: LazyLock<[(Failure, Regex); 4]> = LazyLock::new(|| [
            (Failure::Watchdog, regex(r"(?i)stopped by the (memory )?watchdog|\bran (the PC )?out of memory|Run stopped: memory guard")),
            (Failure::LostEvents, regex(r"(?i)\bevents? (were |was )?lost\b|\blost \d+ (ETW )?events?\b")),
            (Failure::NoFrames, regex(r"(?i)\bno frame times\b|\b0 frame row|PresentMon recorded nothing")),
            (Failure::Access, regex(r"(?i)access is denied|os error 5\b|cannot write to")),
        ]);
        KINDS.iter().find(|(_, words)| words.is_match(line)).map(|(kind, _)| *kind)
    }

    fn labels(self) -> &'static str {
        match self {
            Self::Watchdog => "bug,watchdog",
            Self::LostEvents | Self::NoFrames => "bug,presentmon",
            Self::Access | Self::Other => "bug",
        }
    }
}

fn regex(pattern: &str) -> Regex { Regex::new(pattern).expect("fixed pattern") }

fn utf16_layout(raw: &[u8]) -> Option<(bool, usize)> {
    if raw.starts_with(b"\xff\xfe") {
        return Some((false, 2));
    }
    if raw.starts_with(b"\xfe\xff") {
        return Some((true, 2));
    }
    if raw.len() >= 4 {
        let sample = &raw[..raw.len().min(256)];
        let even_nuls = (0..sample.len()).step_by(2).filter(|&i| sample[i] == 0).count();
        let odd_nuls = (1..sample.len()).step_by(2).filter(|&i| sample[i] == 0).count();
        if odd_nuls > sample.len() / 6 && even_nuls == 0 {
            return Some((false, 0));
        }
        if even_nuls > sample.len() / 6 && odd_nuls == 0 {
            return Some((true, 0));
        }
    }
    None
}

pub(crate) fn is_utf16_bytes(raw: &[u8]) -> bool {
    utf16_layout(raw).is_some()
}

/// Decodes UTF-8 (stripping an optional UTF-8 BOM) or UTF-16LE/BE text bytes
/// (with BOM or via alternating-NUL detection on the first 256 bytes).
/// Adapted from DatUub's activity-workbench `scrub.rs` (GPL-3.0-or-later).
pub(crate) fn decode_text_bytes(raw: &[u8]) -> String {
    // Windows PowerShell writes UTF-8 JSON and CSV with this marker.
    let raw = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw);
    if let Some((be, offset)) = utf16_layout(raw) {
        let units: Vec<u16> = raw[offset..]
            .chunks_exact(2)
            .map(|c| if be { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) })
            .collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(raw).into_owned()
}

fn is_base64_line(line: &str) -> bool {
    let t = line.trim();
    !t.is_empty()
        && t.len() >= 4
        && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=')
}

/// Redacts both terminated and truncated/unterminated PEM private-key blocks.
fn scrub_pem_blocks(text: &str) -> String {
    static PEM_BEGIN: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----"));
    static PEM_END: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)-----END [A-Z0-9 ]*PRIVATE KEY-----"));
    let mut out = String::with_capacity(text.len());
    let mut consumed = 0usize;
    let mut search_from = 0usize;
    while let Some(begin) = PEM_BEGIN.find(&text[search_from..]) {
        let begin_start = search_from + begin.start();
        let header_end = search_from + begin.end();
        out.push_str(&text[consumed..begin_start]);
        out.push_str("<secret>");
        let block_end = match PEM_END.find(&text[header_end..]) {
            Some(end) if end.start() <= 8192 => header_end + end.end(),
            _ => {
                // Unterminated: consume the rest of the header line (when it
                // is base64) plus following base64 body lines.
                let mut idx = header_end;
                let mut first_line = true;
                while idx < text.len() {
                    let rest = &text[idx..];
                    let line_len = rest.find('\n').map_or(rest.len(), |p| p + 1);
                    let line = &rest[..line_len];
                    let check = if first_line { line.trim_end_matches(['\r', '\n']) } else { line };
                    first_line = false;
                    if check.trim().is_empty() || is_base64_line(check) {
                        idx += line_len;
                        if line_len == 0 {
                            break;
                        }
                    } else {
                        break;
                    }
                }
                idx
            }
        };
        consumed = block_end;
        search_from = block_end;
        if search_from >= text.len() {
            break;
        }
    }
    out.push_str(&text[consumed.min(text.len())..]);
    out
}

/// Redacts `Authorization: Bearer/Basic/Bot/Token ...`, standalone `Bearer`/`Basic`,
/// and standalone `Bot`/`Token` values that contain non-letter token characters
/// (so prose like `token received` stays untouched).
fn scrub_auth_headers(text: &str) -> String {
    static AUTH: LazyLock<Regex> = LazyLock::new(|| regex(
        r#"(?i)\b((?:authorization["']?\s*[:=]\s*["']?)?(bearer|basic|bot|token))(?:\s+|%20)([A-Za-z0-9+/_.~=-]{6,})"#));
    AUTH.replace_all(text, |caps: &Captures| {
        let prefix = &caps[1];
        let scheme = &caps[2];
        let value = &caps[3];
        let has_auth_header = prefix.len() > scheme.len();
        let is_bearer_or_basic = scheme.eq_ignore_ascii_case("bearer") || scheme.eq_ignore_ascii_case("basic");
        let looks_like_token = value.bytes().any(|b| b.is_ascii_digit() || matches!(b, b'+' | b'/' | b'_' | b'~' | b'=' | b'-'));
        if has_auth_header || (is_bearer_or_basic && value.len() >= 8) || looks_like_token {
            format!("{prefix} <secret>")
        } else {
            caps[0].to_string()
        }
    }).into_owned()
}

/// Redacts valid non-loopback, non-unspecified IPv6 addresses (including `%zone`
/// suffixes on link-local addresses) while leaving `::`, `::1`, timestamps and
/// non-IP tokens untouched.
fn scrub_ipv6(text: &str) -> String {
    static IPV6_CAND: LazyLock<Regex> = LazyLock::new(|| regex(r"[0-9A-Fa-f]{0,4}(?::[0-9A-Fa-f]{0,4}){2,7}(?:%[A-Za-z0-9._-]+)?"));
    IPV6_CAND
        .replace_all(text, |caps: &Captures| {
            let raw = caps.get(0).map_or("", |m| m.as_str());
            let addr = raw.split('%').next().unwrap_or(raw);
            if addr == "::" || addr == "::1" {
                return raw.to_string();
            }
            match addr.parse::<std::net::IpAddr>() {
                Ok(std::net::IpAddr::V6(ip)) if !ip.is_loopback() && !ip.is_unspecified() => "<address>".to_string(),
                _ => raw.to_string(),
            }
        })
        .into_owned()
}

/// Takes out what could identify the user or give access to something. `names` are the account and
/// computer names of this PC, the longest first, because one can start with another.
fn clean(text: &str, names: &[String]) -> String { clean_words(text, &name_words(names)) }

/// One pattern for each name: the name as a word of its own.
fn name_words(names: &[String]) -> Vec<Regex> {
    names.iter().map(|name| regex(&format!(r"(?i)(^|[^\w<]){}($|[^\w>])", regex::escape(name)))).collect()
}

/// `clean` with the patterns of the names already made.
fn clean_words(text: &str, words: &[Regex]) -> String {
    static CONTROL: LazyLock<Regex> = LazyLock::new(|| regex(r"\x1b\[[0-9;?]*[A-Za-z]|[\x00-\x08\x0b-\x1f\x7f]"));
    // Also with forward or doubled slashes, as in JSON. A name with spaces ends at the next slash. `home` is that of
    // Linux, also as Proton shows it to a program (`Z:\home\name`).
    static HOME: LazyLock<Regex> = LazyLock::new(|| regex(
        r#"(?i)([\\/](?:Users|Documents and Settings|home)[\\/]+)(?:[^\\/:*?"'<>|\r\n]+([\\/])|[^\\/\s:*?"'<>|,;)]+)"#));
    static URLENC_HOME: LazyLock<Regex> = LazyLock::new(|| regex(
        r#"(?i)((?:%(?:25)?(?:2F|5C)|[\\/])(?:Users|Documents(?:%20|%2520)and(?:%20|%2520)Settings|home)(?:%(?:25)?(?:2F|5C)|[\\/])+)(?:(?:[^%/\\\s&"'<>|,;)]+|%25?20)+(%(?:25)?(?:2F|5C)|[\\/])|[^%/\\\s&"'<>|,;)]+)"#));
    // Anchor before `\\` so `\\?\d:\users\bob\x` and JSON-escaped `C:\\Users\\bob\\a.zip` are not treated as UNC shares.
    static UNC_SHARE: LazyLock<Regex> = LazyLock::new(|| regex(r#"(^|[^:\\\w])(\\\\[A-Za-z][A-Za-z0-9._-]*(?:\\[^\\\s"'<>|]+){2,})"#));
    static SECRETS: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| vec![
        (regex(r#"(?i)file(?:%3A|%253A)(?:%2F|%252F){2}[^\s"'<>|&;,:]+"#), "<prefix>"),
        (regex(r#"(?i)(?:%255C%255C|%5C%5C)[^\s"'<>|&;,:]+?(?:%255C|%252F|%5C|%2F|[\\/])(?:Users|Documents(?:%20|%2520)and(?:%20|%2520)Settings|home)(?:%255C|%252F|%5C|%2F|[\\/])[^\s"'<>|&;,:]+"#), "<prefix>"),
        (regex(r#"(?i)(?:%255C%255C|%5C%5C)[^\s"'<>|&;,:]+?(?:%255C|%252F|%5C|%2F|[\\/])[^\s"'<>|&;,:]+?(?:%255C|%252F|%5C|%2F|[\\/])[^\s"'<>|&;,:]+"#), "<prefix>"),
        (regex(r#"(?i)(^|[^A-Za-z0-9_:])(?:%252F%252F|%2F%2F)[A-Za-z][^\s"'<>|&;,:]*?(?:%255C|%252F|%5C|%2F|[\\/])[^\s"'<>|&;,:]+?(?:%255C|%252F|%5C|%2F|[\\/])[^\s"'<>|&;,:]+"#), "$1<prefix>"),
        (regex(r"(?i)((?:[\\/]|%(?:25)?(?:2F|5C))userdata(?:[\\/]|%(?:25)?(?:2F|5C))+)\d+"), "$1<user>"),
        (regex(r"\b7656119\d{10}\b"), "<user>"),
        (regex(r"\b(?:gh[a-z]_|github_pat_|glpat-|sk-|sk_|xox[a-z]-|AKIA|ASIA|AIza|mfa\.)[A-Za-z0-9_-]{16,}"), "<secret>"),
        (regex(r"(?i)\bACTV-[A-F0-9]{4,8}-[A-F0-9]{4,8}\b"), "<secret>"),
        // Discord: the token of an account or a bot, and the address of a webhook, which needs no other token.
        (regex(r"\b[A-Za-z0-9_-]{23,28}\.[A-Za-z0-9_-]{6}\.[A-Za-z0-9_-]{27,}"), "<secret>"),
        (regex(r#"(?i)((?:(?:ptb|canary)\.)?discord(?:app)?\.com/api/(?:v\d+/)?webhooks/)[^\s"'<>]+"#), "$1<secret>"),
        (regex(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_.-]+"), "<secret>"),
        // One in quotes can have spaces.
        (regex(r#"(?i)([A-Z0-9_-]*(?:token|secret|passw(?:or)?d|api[_-]?key|webhook))("?'?\s*[:=]\s*)"[^"\r\n]+""#), "$1$2\"<secret>\""),
        (regex(r#"(?i)([A-Z0-9_-]*(?:token|secret|passw(?:or)?d|api[_-]?key|webhook))("?'?\s*[:=]\s*)'[^'\r\n]+'"#), "$1$2'<secret>'"),
        (regex(r#"(?i)([A-Z0-9_-]*(?:token|secret|passw(?:or)?d|api[_-]?key|webhook))("?'?\s*[:=]\s*)[^\s"'<,;&][^\s"',;&]*"#), "$1$2<secret>"),
        (regex(r#"(?i)(\b(?:username|user_name|computername|computer_name|pcname|pc_name|hostname|host_name|machine_name|device_name|userdomain|serial_number|serialnumber)["']?\s*[:=]\s*)"[^"\r\n]+""#), "$1\"<user>\""),
        (regex(r#"(?i)(\b(?:username|user_name|computername|computer_name|pcname|pc_name|hostname|host_name|machine_name|device_name|userdomain|serial_number|serialnumber)["']?\s*[:=]\s*)'[^'\r\n]+'"#), "$1'<user>'"),
        (regex(r#"(?i)(\b(?:username|user_name|computername|computer_name|pcname|pc_name|hostname|host_name|machine_name|device_name|userdomain|serial_number|serialnumber)["']?\s*[:=]\s*)[^\s"'<,;&][^\s"',;&]*"#), "$1<user>"),
        (regex(r"(?i)\b([a-z][a-z0-9+.-]*://)[^\s/@]+@"), "$1"),
        (regex(r"(?i)[A-Za-z0-9._%+\-]{1,64}(?:%40|%2540)(?:[A-Za-z0-9-]{1,63}\.){1,8}[A-Za-z]{2,24}\b"), "<email>"),
        (regex(r"(?i)\b[A-Z0-9._%+-]+@[A-Z0-9-]+(?:\.[A-Z0-9-]+)*\.[A-Z]{2,}\b"), "<email>"),
        (regex(r"\bS-1-5-21(?:-\d+)+"), "<user>"),
        (regex(r"(?i)\b(?:[0-9A-F]{2}[:-]){5}[0-9A-F]{2}\b"), "<address>"),
        // Four numbers can be the version of a program too. Only those of a home network, and those with a port, are
        // surely an address.
        (regex(r"\b(?:10\.\d{1,3}|192\.168|169\.254|172\.(?:1[6-9]|2\d|3[01]))\.\d{1,3}\.\d{1,3}\b"), "<address>"),
        (regex(r"\b(?:\d{1,3}\.){3}\d{1,3}(:\d{2,5})\b"), "<address>$1"),
    ]);
    let text = CONTROL.replace_all(text, "");
    let text = scrub_pem_blocks(&text);
    let mut text = HOME
        .replace_all(&text, |found: &Captures| {
            format!("{}<user>{}", &found[1], found.get(2).map_or("", |slash| slash.as_str()))
        })
        .into_owned();
    static PREFIX: LazyLock<Regex> = LazyLock::new(|| regex(
        r#"(?i)(?:[\\/]+[^\s"<>/\\,;]+)*[\\/]+(?:compatdata[\\/]+\d+[\\/]+pfx|\.wine|drive_c)(?:[\\/]+[^\s"<>/\\,;]*)*"#));
    text = PREFIX.replace_all(&text, "<prefix>").into_owned();
    text = UNC_SHARE.replace_all(&text, "$1<prefix>").into_owned();
    for (pattern, instead) in SECRETS.iter() {
        text = pattern.replace_all(&text, *instead).into_owned();
    }
    text = URLENC_HOME
        .replace_all(&text, |found: &Captures| {
            format!("{}<user>{}", &found[1], found.get(2).map_or("", |slash| slash.as_str()))
        })
        .into_owned();
    text = scrub_auth_headers(&text);
    text = scrub_ipv6(&text);
    for word in words {
        // Twice, because two names next to each other share the character between them.
        for _ in 0..2 { text = word.replace_all(&text, "$1<user>$2").into_owned(); }
    }
    text
}

/// `text` as it may go into a file that users share.
pub(crate) fn clean_copy(text: &str) -> String {
    // The patterns are made once. They were made again for every text: each file of a ZIP, and each string in an
    // answer of the command line, which can be thousands.
    static WORDS: LazyLock<Vec<Regex>> = LazyLock::new(|| name_words(&private_names()));
    clean_words(text, &WORDS)
}

/// The names `clean` must take out. Names that say nothing about a person stay, or logs get hard to read.
fn private_names() -> Vec<String> {
    // The names of Linux systems and of a Steam Deck are those that a PC gets when nobody chooses one.
    const COMMON: [&str; 20] = ["admin", "administrator", "user", "owner", "default", "public", "guest", "system", "root", "steamuser", "workgroup",
        "localhost", "linux", "fedora", "ubuntu", "debian", "arch", "steamdeck", "deck", "bazzite"];
    let last = |text: &str| text.rsplit(['\\', '/']).next().unwrap_or("").trim().to_string();
    // Linux has the first three of its own names, and its name of the PC in a file.
    let host = if cfg!(windows) { None } else { std::fs::read_to_string("/proc/sys/kernel/hostname").ok() };
    let mut names: Vec<String> = ["USER", "LOGNAME", "HOME", "HOSTNAME", "USERNAME", "USERPROFILE", "COMPUTERNAME", "USERDOMAIN"]
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .chain(host)
        .chain(crate::session_user::behind_elevation().map(|user| user.account.clone()))
        .map(|value| last(&value))
        .filter(|name| name.chars().count() >= 3 && !COMMON.contains(&name.to_lowercase().as_str()))
        .collect();
    names.sort_by_key(|name| std::cmp::Reverse(name.len()));
    names.dedup();
    names
}

/// One line of at most `max` characters.
fn clip(text: &str, max: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max { return line; }
    line.chars().take(max.saturating_sub(3)).collect::<String>() + "..."
}

/// "Exit 1" says little, so the last STOP or error line of the log stands in for it.
fn plain_reason(reason: &str, log: &[String]) -> String {
    static EXIT: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)^\s*exit (code )?-?\d+\.?\s*$"));
    static STOP: LazyLock<Regex> = LazyLock::new(|| regex(r"\bSTOP: |STOPPED BY |(?i:\berror\b|\bexception\b)"));
    static PREFIX: LazyLock<Regex> = LazyLock::new(|| regex(r"^(?:\[\d\d:\d\d:\d\d\] )?(?:\[stderr\] )?\s*"));
    if !EXIT.is_match(reason) { return reason.to_string(); }
    log.iter().rev().take(MAX_LOG_LINES)
        .find(|line| STOP.is_match(line) && !line.contains("[run:"))
        .map_or_else(|| reason.to_string(), |line| PREFIX.replace(line, "").into_owned())
}

fn title(report: &Report, reason: &str, failure: Failure) -> String {
    if reason.trim().is_empty() { return "[Bug] ".to_string(); }
    let what = [&report.scene, &report.build].into_iter().find(|text| !text.is_empty()).map_or("Run", String::as_str);
    let how = match failure {
        Failure::Watchdog => "stopped by memory watchdog".to_string(),
        Failure::LostEvents => "failed: PresentMon ETW events lost".to_string(),
        Failure::NoFrames => "failed: PresentMon recorded no frames".to_string(),
        Failure::Access => "failed: access denied".to_string(),
        Failure::Other => format!("failed: {}", clip(reason, 90)),
    };
    format!("[Bug] {what} {how}")
}

/// The build with its console, such as `funk-larp-06098d-ss`, when the log names that one.
fn build_with_console(build: &str, log: &[String]) -> String {
    let console = regex(&format!(r"{}-(?:ss|sx)\b", regex::escape(build)));
    log.iter().rev()
        .find_map(|line| console.find(line))
        .filter(|_| !build.is_empty())
        .map_or_else(|| build.to_string(), |found| found.as_str().to_string())
}

fn body(report: &Report, reason: &str, system: &System, shown: &[String], total: usize) -> String {
    let kit = match crate::normalize_kit(&report.kit).as_str() {
        "freecam" => "Freecam",
        _ => crate::KIT_LABEL,
    };
    let mut text = String::from("**What happened?**\n\n<!-- What did you do, and what did you expect? -->\n\n### Details\n\n");
    let error = if reason.trim().is_empty() { String::new() } else { format!("`{}`", clip(reason, 160).replace('`', "'")) };
    for (name, value) in [
        ("Macabre Bench Tool", concat!("v", env!("CARGO_PKG_VERSION"))),
        ("Kit", kit),
        ("Build", &report.build),
        ("Scene", &report.scene),
        ("Error", &error),
        ("Windows", &system.windows),
        ("RAM", &system.memory),
        ("Rights", &system.rights),
    ] {
        if !value.is_empty() { text += &format!("- {name}: {value}\n"); }
    }
    if total == 0 { return text; }
    text += &if shown.len() < total {
        format!("\n### Log (last {} of {} lines)\n\n<!-- Macabre Bench Tool copied the full log. Paste it below if it helps. -->\n", shown.len(), total)
    } else {
        "\n### Log\n".to_string()
    };
    text + "\n```text\n" + &shown.join("\n") + "\n```\n"
}

fn build_issue(report: Report, system: &System, names: &[String]) -> Issue {
    // One text, so a secret that spans lines is found too.
    let log = clean(&report.log.join("\n"), names);
    let lines: Vec<String> = log.lines().map(str::to_string).collect();
    let reason = plain_reason(&clean(&report.reason, names), &lines);
    let report = Report {
        scene: clip(&clean(&report.scene, names), 50),
        build: clip(&build_with_console(&clean(&report.build, names), &lines), 80),
        ..report
    };
    let failure = if reason.trim().is_empty() { Failure::Other } else { Failure::find(&reason, &lines) };
    let title = title(&report, &reason, failure);
    let mut cut = false;
    let mut shown: Vec<String> = lines[lines.len().saturating_sub(MAX_LOG_LINES)..].iter()
        .map(|line| {
            let long = line.chars().count() > MAX_LINE_CHARS;
            cut |= long;
            let line = if long { line.chars().take(MAX_LINE_CHARS).collect::<String>() + "..." } else { line.clone() };
            line.replace("```", "'''")
        })
        .collect();
    loop {
        let url = Url::parse_with_params(NEW_ISSUE, [
            ("title", title.as_str()),
            ("labels", failure.labels()),
            ("body", &body(&report, &reason, system, &shown, lines.len())),
        ]).expect("fixed address");
        if url.as_str().len() <= MAX_URL || shown.is_empty() {
            return Issue { url: url.into(), shortened: cut || shown.len() < lines.len(), log };
        }
        shown.remove(0);
    }
}

fn quiet_output(program: &str, args: &[&str]) -> String {
    crate::no_window(Command::new(crate::hw_meta::windows_tool(program)).args(args).stdin(std::process::Stdio::null()))
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default()
}

/// "Windows 11 (10.0.26200.1234)" from the output of `ver`, which is translated around the number.
fn windows_name(ver: &str) -> String {
    let Some(version) = regex(r"\d+\.\d+\.(\d+)(?:\.\d+)?").captures(ver) else { return "unknown".to_string() };
    let release = if version[1].parse::<u32>().unwrap_or(0) >= 22000 { "Windows 11" } else { "Windows 10 or older" };
    format!("{release} ({})", &version[0])
}

/// From `whoami /groups`: the ids are the same in every language, the names are not.
fn rights(groups: &str) -> &'static str {
    let has = |sid: &str| groups.split(|c: char| c.is_whitespace() || c == ',' || c == '"').any(|word| word == sid);
    const HIGH_INTEGRITY: &str = "S-1-16-12288";
    const SYSTEM_INTEGRITY: &str = "S-1-16-16384";
    const PERFORMANCE_LOG_USERS: &str = "S-1-5-32-559";
    if has(HIGH_INTEGRITY) || has(SYSTEM_INTEGRITY) { return "Administrator"; }
    if has(PERFORMANCE_LOG_USERS) { return "Performance Log Users"; }
    if groups.trim().is_empty() { "unknown" } else { "Standard" }
}

fn system() -> System {
    let gb = |mb: u64| mb as f64 / 1024.0;
    System {
        windows: windows_name(&quiet_output("cmd", &["/d", "/c", "ver"])),
        memory: crate::memguard::ram_mb().map_or_else(|| "unknown".to_string(), |(total, free)| {
            format!("{:.1} GB, {:.1} GB free when reported", gb(total), gb(free))
        }),
        rights: rights(&quiet_output("whoami", &["/groups", "/fo", "csv", "/nh"])).to_string(),
    }
}

/// The address and the full cleaned log. Opens nothing yet: the page copies the log first, while it still has the focus.
#[tauri::command]
pub(crate) async fn prepare_issue_report(report: Report) -> Result<Value, String> {
    tokio::task::spawn_blocking(move || {
        let issue = build_issue(report, &system(), &private_names());
        json!({"url": issue.url, "log": issue.log, "shortened": issue.shortened})
    }).await.map_err(|err| err.to_string())
}

fn is_issue_page(url: &str) -> bool {
    url.len() <= MAX_URL && url.strip_prefix(NEW_ISSUE).is_some_and(|rest| rest.starts_with('?'))
}

#[tauri::command]
pub(crate) fn open_issue_page(url: String) -> Result<(), String> {
    if !is_issue_page(&url) { return Err("Not the issue page of the app.".to_string()); }
    tauri_plugin_opener::open_url(url, None::<&str>).map_err(|err| format!("Could not open the browser: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn issue(report: Report) -> (Issue, HashMap<String, String>) {
        let system = System { windows: "Windows 11 (10.0.26200.1)".into(), memory: "31.8 GB, 4.2 GB free when reported".into(), rights: "Standard".into() };
        let issue = build_issue(report, &system, &["JANE-PC".to_string(), "jane".to_string()]);
        let fields = Url::parse(&issue.url).unwrap().query_pairs().into_owned().collect();
        (issue, fields)
    }

    fn failed(reason: &str, log: &[&str]) -> Report {
        Report { reason: reason.into(), build: "funk-larp-06098d".into(), scene: "prologue-warm".into(), kit: "Activity Kit".into(),
            log: log.iter().map(|line| line.to_string()).collect() }
    }

    #[test]
    fn a_failed_run_fills_in_the_whole_issue() {
        let (issue, fields) = issue(failed("Exit 1", &[
            "[12:00:01] results: D:\\bench\\results\\funk-larp-06098d-ss",
            "[12:00:02] a & b = 100% #1 + \u{e9} ?x=y",
            "[12:00:03] [stderr] STOP: no frame times for pass 'prologue-warm': Windows lost 1103201 events before PresentMon could read them.",
            "[12:00:04] [run:status] {\"state\":\"FINISHED\",\"code\":1}",
        ]));
        assert!(issue.url.starts_with("https://github.com/ScikuVRC/Macabre-Bench-Tool/issues/new?title="));
        assert!(issue.url.bytes().all(|byte| byte.is_ascii_graphic()), "{}", issue.url);
        assert_eq!(fields.len(), 3, "text from the log must not add fields");
        assert_eq!(fields["title"], "[Bug] prologue-warm failed: PresentMon ETW events lost");
        assert_eq!(fields["labels"], "bug,presentmon");
        for part in [
            concat!("- Macabre Bench Tool: v", env!("CARGO_PKG_VERSION"), "\n"), "- Kit: Activity Kit\n", "- Build: funk-larp-06098d-ss\n",
            "- Scene: prologue-warm\n", "- Error: `STOP: no frame times", "- Windows: Windows 11 (10.0.26200.1)\n", "- RAM: 31.8 GB", "- Rights: Standard\n",
            "a & b = 100% #1 + \u{e9} ?x=y\n",
        ] {
            assert!(fields["body"].contains(part), "{part}: {}", fields["body"]);
        }
        assert!(!issue.shortened);
        assert!(is_issue_page(&issue.url));
    }

    #[test]
    fn title_and_labels_name_the_failure() {
        for (reason, title, labels) in [
            ("Run stopped: memory guard. Free RAM 412 MB, under 500 MB.", "[Bug] prologue-warm stopped by memory watchdog", "bug,watchdog"),
            ("PresentMon recorded nothing.", "[Bug] prologue-warm failed: PresentMon recorded no frames", "bug,presentmon"),
            ("STOP: cannot write to D:\\kit (needed for results): Access is denied. (os error 5)", "[Bug] prologue-warm failed: access denied", "bug"),
            ("The driver\n went away", "[Bug] prologue-warm failed: The driver went away", "bug"),
        ] {
            let (_, fields) = issue(failed(reason, &["memory watchdog running", "PresentMon 2.6.1"]));
            assert_eq!((fields["title"].as_str(), fields["labels"].as_str()), (title, labels));
        }
        let (_, from_log) = issue(failed("Exit 1", &["  prologue STOPPED BY THE MEMORY WATCHDOG: free RAM 300 MB", "done"]));
        assert_eq!(from_log["labels"], "bug,watchdog");
    }

    #[test]
    fn names_secrets_and_addresses_of_linux_and_of_other_programs_are_taken_out() {
        let names = ["jane".to_string()];
        for (text, wanted) in [
            ("/home/bob/.steam/x", "/home/<user>/.steam/x"),
            ("/var/home/bob/x and /home/jane/y", "/var/home/<user>/x and /home/<user>/y"),
            (r"Z:\home\bob\game.log", r"Z:\home\<user>\game.log"),
            (r#"{"p":"Z:\\home\\bob\\x"}"#, r#"{"p":"Z:\\home\\<user>\\x"}"#),
            ("file=C%3A%5CUsers%5Cbob%5Cx", "file=C%3A%5CUsers%5C<user>%5Cx"),
            ("Steam/userdata/12345678/config", "Steam/userdata/<user>/config"),
            ("owner 76561198000000001 ok", "owner <user> ok"),
            ("password: \"two words\", next", "password: \"<secret>\", next"),
            ("{\"api_key\": \"a b c\", \"n\": 1}", "{\"api_key\": \"<secret>\", \"n\": 1}"),
            ("token=abc,def", "token=<secret>,def"),
            ("https://discord.com/api/webhooks/123/abcDEF now", "https://discord.com/api/webhooks/<secret> now"),
            ("adapter 00:1A:2b:3c:4D:5e up", "adapter <address> up"),
            ("from 192.168.1.20 to 8.8.8.8:443", "from <address> to <address>:443"),
            ("jane, jane", "<user>, <user>"),
            // Versions, times and numbers stay.
            ("DLSS 310.1.0.0, Streamline 2.10.3.0, Windows 10.0.26200.1, driver 32.0.15.7652", "DLSS 310.1.0.0, Streamline 2.10.3.0, Windows 10.0.26200.1, driver 32.0.15.7652"),
            ("[12:00:01] frame 16.67 ms at 1920x1080", "[12:00:01] frame 16.67 ms at 1920x1080"),
        ] {
            assert_eq!(clean(text, &names), wanted);
            assert_eq!(clean(wanted, &names), wanted, "a second time changes nothing");
        }
        let discord = format!("{}.{}.{}", "A".repeat(26), "b".repeat(6), "c".repeat(38));
        assert_eq!(clean(&format!("got {discord}!"), &names), "got <secret>!");
    }

    #[test]
    fn a_report_without_a_run_works() {
        let (issue, fields) = issue(Report::default());
        assert_eq!(fields["title"], "[Bug] ");
        assert_eq!(fields["labels"], "bug");
        assert!(!fields["body"].contains("### Log") && !fields["body"].contains("- Error"));
        assert_eq!(issue.log, "");
    }

    #[test]
    fn the_address_stays_short_and_the_copied_log_stays_whole() {
        let line = r#"[12:00:00] C:\Users\jane\x "quoted" <b> & 50% + more"#;
        let long: Vec<String> = (0..5000).map(|n| format!("{line} {n}")).collect();
        let wide = "\u{1f600}".repeat(5000);
        for (text, log) in [
            ("Exit 1".to_string(), long.clone()),
            (wide.clone(), vec![wide.clone(); 200]),
            ("x".repeat(9000), vec!["y".repeat(100_000)]),
        ] {
            let lines = log.len();
            let (issue, fields) = issue(Report { reason: text, build: wide.clone(), scene: wide.clone(), kit: String::new(), log });
            assert!(issue.url.len() <= MAX_URL, "{}", issue.url.len());
            assert!(issue.shortened);
            assert_eq!(issue.log.lines().count(), lines);
            assert!(fields["body"].ends_with("\n```\n"));
        }
        let (_, fields) = issue(Report { reason: "Exit 1".into(), log: long, ..Report::default() });
        assert!(fields["body"].contains("more 4999\n"), "the end of the log is kept");
        assert!(fields["body"].contains("of 5000 lines)"));
    }

    #[test]
    fn a_log_cannot_leave_its_code_block() {
        let (_, fields) = issue(failed("a `b`", &["```", "@someone"]));
        assert_eq!(fields["body"].matches("```").count(), 2);
        assert!(fields["body"].contains("- Error: `a 'b'`\n"));
    }

    #[test]
    fn names_and_secrets_are_taken_out() {
        let names = ["JANE-PC".to_string(), "jane".to_string()];
        for (text, expected) in [
            (r"C:\Users\bob\AppData\x.log", r"C:\Users\<user>\AppData\x.log"),
            (r"C:\Users\Bob Smith\x", r"C:\Users\<user>\x"),
            (r"\\?\d:\users\bob\x", r"\\?\d:\users\<user>\x"),
            (r#"{"zip":"C:\\Users\\bob\\a.zip"}"#, r#"{"zip":"C:\\Users\\<user>\\a.zip"}"#),
            ("C:/Users/bob/x and /c/Users/bob/y", "C:/Users/<user>/x and /c/Users/<user>/y"),
            (r"cannot write to C:\Users\bob (needed for x)", r"cannot write to C:\Users\<user> (needed for x)"),
            (r"D:\jane\game.exe on JANE-PC\Jane", r"D:\<user>\game.exe on <user>\<user>"),
            ("janet and D:\\Game\\game.exe", "janet and D:\\Game\\game.exe"),
            ("mail bob@example.com", "mail <email>"),
            ("https://bob:pw@example.com/x", "https://example.com/x"),
            ("API_TOKEN=abc123 next", "API_TOKEN=<secret> next"),
            (r#""password": "hunter2","#, r#""password": "<secret>","#),
            ("Authorization: Bearer abcdefgh12345", "Authorization: Bearer <secret>"),
            ("sid S-1-5-21-11-22-33-1001", "sid <user>"),
            ("\u{1b}[31mred\u{1b}[0m\ttab", "red\ttab"),
            ("PresentMon 2.6.1, 1103201 ETW events were lost.", "PresentMon 2.6.1, 1103201 ETW events were lost."),
        ] {
            assert_eq!(clean(text, &names), expected);
        }
        let token = format!("ghp{}{}", "_", "a1".repeat(18));
        assert_eq!(clean(&format!("x {token} y"), &names), "x <secret> y");

        let (issue, fields) = issue(failed(r"cannot write to C:\Users\bob\kit (needed for x)", &[r"C:\Users\bob\a", &token]));
        for text in [&issue.log, &fields["body"], &fields["title"]] {
            assert!(!text.contains("bob") && !text.contains(&token), "{text}");
        }
    }

    #[test]
    fn system_details_are_read_in_every_language() {
        assert_eq!(windows_name("\r\nMicrosoft Windows [Versi\u{f3}n 10.0.26200.1234]\r\n"), "Windows 11 (10.0.26200.1234)");
        assert_eq!(windows_name(""), "unknown");
        assert_eq!(rights(r#""Mandatory Label\High","Label","S-1-16-12288","""#), "Administrator");
        assert_eq!(rights(r#""X","Alias","S-1-5-32-559","on""Y","Alias","S-1-5-32-5590","on""#), "Performance Log Users");
        assert_eq!(rights(r#""Y","Alias","S-1-5-32-545","on""#), "Standard");
        #[cfg(windows)]
        {
            let system = system();
            assert!(system.windows.starts_with("Windows 1") && system.memory.contains("GB free") && system.rights != "unknown",
                "{} / {} / {}", system.windows, system.memory, system.rights);
        }
    }

    #[test]
    fn a_copy_is_cleaned_with_the_names_of_this_pc() {
        let names = private_names();
        let text = format!("made by {} on {}, token=abc123", names.first().cloned().unwrap_or_default(), names.last().cloned().unwrap_or_default());
        assert_eq!(clean_copy(&text), clean(&text, &names));
        assert!(clean_copy(&text).ends_with("token=<secret>"));
    }

    #[test]
    fn only_the_issue_page_can_be_opened() {
        for url in ["https://example.com/", "https://github.com/ScikuVRC/Macabre-Bench-Tool/issues/newer?x", "file:///C:/Windows/System32/cmd.exe", ""] {
            assert!(!is_issue_page(url), "{url}");
        }
    }
}

#[test]
fn linux_identity_and_prefix_are_private() {
    let text = clean("/home/someone/file alice myhost /games/compatdata/42/pfx/drive_c/private", &["alice".into(), "myhost".into()]);
    for secret in ["someone", "alice", "myhost", "private"] { assert!(!text.contains(secret), "{text}"); }
    let windows_prefix = clean(r"C:\Users\bob\SteamLibrary\steamapps\compatdata\42\pfx\drive_c\private", &[]);
    assert!(!windows_prefix.contains("bob") && !windows_prefix.contains("SteamLibrary") && !windows_prefix.contains("compatdata") && !windows_prefix.contains("private"), "{windows_prefix}");
    let json_prefix = clean(r#"{"path":"C:\\Users\\bob\\SteamLibrary\\steamapps\\compatdata\\42\\pfx\\drive_c\\private"}"#, &[]);
    assert!(!json_prefix.contains("bob") && !json_prefix.contains("SteamLibrary") && !json_prefix.contains("compatdata") && !json_prefix.contains("private"), "{json_prefix}");
    let extra = clean("https://discord.com/api/webhooks/123456/AbCdEfGhIjKlMnOp mac=AA:BB:CC:DD:EE:FF {\"webhook\":\"secretval\"}", &[]);
    assert!(!extra.contains("AbCdEfGhIjKlMnOp") && !extra.contains("AA:BB:CC:DD:EE:FF") && !extra.contains("secretval"), "{extra}");
}

#[test]
fn decode_text_bytes_handles_utf8_bom_and_utf16_variants() {
    let sample = "user=alice\n";
    let mut utf8_bom = b"\xef\xbb\xbf".to_vec();
    utf8_bom.extend_from_slice(sample.as_bytes());
    assert_eq!(decode_text_bytes(&utf8_bom), sample);

    let mut utf16le_bom = b"\xff\xfe".to_vec();
    for u in sample.encode_utf16() {
        utf16le_bom.extend_from_slice(&u.to_le_bytes());
    }
    assert_eq!(decode_text_bytes(&utf16le_bom), sample);

    let mut utf16le_nobom = Vec::new();
    for u in sample.encode_utf16() {
        utf16le_nobom.extend_from_slice(&u.to_le_bytes());
    }
    assert_eq!(decode_text_bytes(&utf16le_nobom), sample);

    let mut utf16be_bom = b"\xfe\xff".to_vec();
    for u in sample.encode_utf16() {
        utf16be_bom.extend_from_slice(&u.to_be_bytes());
    }
    assert_eq!(decode_text_bytes(&utf16be_bom), sample);

    let mut utf16be_nobom = Vec::new();
    for u in sample.encode_utf16() {
        utf16be_nobom.extend_from_slice(&u.to_be_bytes());
    }
    assert_eq!(decode_text_bytes(&utf16be_nobom), sample);
}

#[test]
fn hardened_pii_patterns_and_idempotency() {
    let names = ["jane".to_string()];
    let cases = [
        // Double-encoded and mixed-separator user paths.
        ("file=C%3A%255CUsers%255Cbob%255Cx", "file=C%3A%255CUsers%255C<user>%255Cx"),
        ("path=%252Fhome%252Fbob%252Flog", "path=%252Fhome%252F<user>%252Flog"),
        ("C%3A%5CDocuments%20and%20Settings%5Cbob%5Cx", "C%3A%5CDocuments%20and%20Settings%5C<user>%5Cx"),
        ("url=C%3A%255CDocuments%2520and%2520Settings%252FBob%2520Smith/x", "url=C%3A%255CDocuments%2520and%2520Settings%252F<user>/x"),
        ("file%3A%2F%2F%2Fhome%2Fbob%2Ffoo.log", "<prefix>"),
        ("file%253A%252F%252FC%3A%2FUsers%2Fbob%2Fx", "<prefix>"),
        // Encoded UNC paths.
        ("%5C%5CDESKTOP-XYZ%5Cshare%5CUsers%5Cbob%5Clog.txt", "<prefix>"),
        ("%255C%255CSERVER-PC%255Cshare%255Cfile.txt", "<prefix>"),
        ("p=%2F%2FSERVER-PC%2Fshare%2Ffile.txt", "p=<prefix>"),
        // URL-encoded Steam userdata paths.
        ("Steam%5Cuserdata%5C12345678%5Cconfig", "Steam%5Cuserdata%5C<user>%5Cconfig"),
        ("Steam%2Fuserdata%2F12345678%2Fconfig", "Steam%2Fuserdata%2F<user>%2Fconfig"),
        ("Steam%255Cuserdata%255C12345678%255Cconfig", "Steam%255Cuserdata%255C<user>%255Cconfig"),
        // URL-encoded emails.
        ("mail=bob%40example.com&ok=1", "mail=<email>&ok=1"),
        ("mail=alice%2540sub.example.org", "mail=<email>"),
        // Plain UNC share paths without breaking device paths or JSON-escaped paths.
        (r"\\SERVER-PC\share\file.txt", "<prefix>"),
        (r"copy \\DESKTOP-XYZ\builds\run\log.txt ok", "copy <prefix> ok"),
        (r"\\?\d:\users\bob\x", r"\\?\d:\users\<user>\x"),
        (r#"{"zip":"C:\\Users\\bob\\a.zip"}"#, r#"{"zip":"C:\\Users\\<user>\\a.zip"}"#),
        // Private key=value pairs (valid JSON preserved, idempotent).
        ("username=alice user_name=bob", "username=<user> user_name=<user>"),
        (r#"{"hostname": "DESKTOP-XYZ", "pc_name": "SERVER-PC", "serial_number": "SN9988"}"#,
         r#"{"hostname": "<user>", "pc_name": "<user>", "serial_number": "<user>"}"#),
        ("computername=SERVER-PC pcname=MYPC host_name=myhost machine_name=BOX1 device_name=DEV1 computer_name=SRV2 userdomain=HOME serialnumber=AB12",
         "computername=<user> pcname=<user> host_name=<user> machine_name=<user> device_name=<user> computer_name=<user> userdomain=<user> serialnumber=<user>"),
        // Discord PTB/Canary webhooks, auth headers, and activation codes.
        ("https://ptb.discord.com/api/v10/webhooks/123456/AbCdEfGhIj", "https://ptb.discord.com/api/v10/webhooks/<secret>"),
        ("https://canary.discord.com/api/webhooks/123456/AbCdEfGhIj", "https://canary.discord.com/api/webhooks/<secret>"),
        ("Authorization: Bot abcdefgh12345", "Authorization: Bot <secret>"),
        ("Authorization: Token abcdefgh12345", "Authorization: Token <secret>"),
        ("Bot abcdef123456", "Bot <secret>"),
        ("Token my_token_val", "Token <secret>"),
        ("token received ok", "token received ok"),
        ("code ACTV-1A2B-3C4D5E6F done", "code <secret> done"),
        // IPv6 validation: redact non-loopback/non-unspecified, keep ::, ::1, timestamps and non-IP tokens.
        ("src 2001:db8::1 dst fd12:3456:789a::1 ll fe80::1ff:fe23:4567:890a%eth0", "src <address> dst <address> ll <address>"),
        ("loop ::1 unspec :: full_loop 0:0:0:0:0:0:0:1 time 12:00:01 word dead:beef:cafe", "loop ::1 unspec :: full_loop 0:0:0:0:0:0:0:1 time 12:00:01 word dead:beef:cafe"),
        // URL-encoded URL with https%3A%2F%2F must not be misclassified as UNC share.
        ("https%3A%2F%2Fexample.com%2Fa%2Fb", "https%3A%2F%2Fexample.com%2Fa%2Fb"),
    ];
    for (input, expected) in cases {
        let once = clean(input, &names);
        assert_eq!(once, expected, "input: {input}");
        assert_eq!(clean(&once, &names), expected, "idempotency failed for: {once}");
    }

    // Valid JSON stays valid JSON after scrubbing.
    let json_in = r#"{"hostname":"DESKTOP-XYZ","username":"alice","serial_number":"SN1234"}"#;
    let json_out = clean(json_in, &names);
    let parsed: serde_json::Value = serde_json::from_str(&json_out).unwrap();
    assert_eq!(parsed["hostname"], "<user>");
    assert_eq!(parsed["username"], "<user>");
    assert_eq!(parsed["serial_number"], "<user>");

    // PEM private key blocks: terminated and truncated/unterminated (constructed dynamically for guards.sh).
    let begin_rsa = format!("-----{} {}-----", "BEGIN", "RSA PRIVATE KEY");
    let end_rsa = format!("-----{} {}-----", "END", "RSA PRIVATE KEY");
    let terminated = format!("before {begin_rsa}\nMIIEowIBAAKCAQEA\n{end_rsa} after");
    assert_eq!(clean(&terminated, &names), "before <secret> after");
    assert_eq!(clean(&clean(&terminated, &names), &names), "before <secret> after");

    let begin_pkcs8 = format!("-----{} {}-----", "BEGIN", "PKCS8 PRIVATE KEY");
    let truncated = format!("hdr\n{begin_pkcs8}\nMIIEvgIBADANBgkqhkiG9w0B\nAAAAbbbbCCCCdddd\n\n[12:00:01] ok");
    let scrubbed_trunc = clean(&truncated, &names);
    assert_eq!(scrubbed_trunc, "hdr\n<secret>[12:00:01] ok");
    assert!(!scrubbed_trunc.contains("MIIEvg"));
    assert_eq!(clean(&scrubbed_trunc, &names), scrubbed_trunc);
}
