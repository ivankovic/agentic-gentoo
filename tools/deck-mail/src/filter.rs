//! The screener and the filter: what new mail in the inbox gets, after notmuch new (its post-new
//! hook runs `deck-mail filter`). Gmail never sees these tags; the inbox there stays as it was.
//!
//!   screener  the first mail from a sender you don't know: the view's Screener tab, not its
//!             Inbox, until `screener allow` (the view's A) lets them in or `block` (B) bins them
//!   suspect   something says it's spam: a failed DMARC, a lookalike of a domain you know,
//!             bogofilter, or the language model if one is set up (neither for an allowed
//!             sender). Also in the Screener tab.
//!   deleted   from a blocked sender: Gmail's Bin at the next sync
//!
//! A sender you know: someone you wrote to, an `allow` line in ~/.config/deck-mail/senders, or
//! someone whose mail you kept from before the screener started (its start is in the state folder).

use crate::{mail, notmuch, paths, setup};
use anyhow::{Context, Result, bail};
use mailparse::{MailHeaderMap, ParsedMail};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::process::{Command, Stdio};

pub const SENDERS_EXAMPLE: &str = "\
# deck-mail's screener: one rule a line, for an address or a whole @domain. On deck only.
#   allow  their new mail goes straight to the Inbox; bogofilter isn't asked about it, but a
#          failed DMARC (a forged sender) still marks it suspect
#   block  their new mail goes to the Bin
# The view's A and B write these lines; `deck-mail screener allow|block|forget ADDRESS` too.
";

pub const FILTER_EXAMPLE: &str = "\
# deck-mail filter: an optional language model for mail the other checks can't decide on.
# Any OpenAI-compatible chat endpoint (llama.cpp's llama-server, ollama). On deck only.
# Mail goes to it: only point it at a machine of yours.
#llm-url    http://localhost:8080/v1/chat/completions
#llm-model  qwen3-8b
#llm-max    5            # at most this many mails a sync
";

const TRAIN_EVERY: u64 = 86400;
const TRAIN_LIMIT: usize = 4000; // mails of each kind
/// Too little spam and bogofilter only guesses: no verdicts until it has learned from this many.
const TRAIN_MIN: (usize, usize) = (50, 200); // spam, other

pub fn senders_path() -> PathBuf {
    paths::config().join("senders")
}

pub fn filter_path() -> PathBuf {
    paths::config().join("filter")
}

fn wordlist() -> PathBuf {
    paths::state().join("bogofilter")
}

fn log_path() -> PathBuf {
    paths::state().join("filter.json")
}

#[derive(Default, Debug, PartialEq)]
pub struct Rules {
    pub allow: HashSet<String>,
    pub block: HashSet<String>,
}

pub fn parse_rules(text: &str) -> Rules {
    let mut r = Rules::default();
    for line in text.lines() {
        let words: Vec<&str> = line.split('#').next().unwrap_or("").split_whitespace().collect();
        match words[..] {
            ["allow", who] => r.allow.insert(who.to_lowercase()),
            ["block", who] => r.block.insert(who.to_lowercase()),
            _ => false,
        };
    }
    r
}

pub fn rules() -> Rules {
    parse_rules(&std::fs::read_to_string(senders_path()).unwrap_or_default())
}

/// allow, block or None: the address's own line first, then its domain's.
pub fn rule_for(rules: &Rules, addr: &str) -> Option<&'static str> {
    let domain = format!("@{}", addr.rsplit_once('@').map_or(addr, |(_, d)| d));
    for key in [addr, domain.as_str()] {
        if rules.block.contains(key) {
            return Some("block");
        }
        if rules.allow.contains(key) {
            return Some("allow");
        }
    }
    None
}

/// The registrable part, near enough: example.co.uk, example.com.
pub fn base_domain(d: &str) -> String {
    let parts: Vec<&str> = d.split('.').collect();
    let n = if parts.len() >= 3 && parts[parts.len() - 1].len() == 2 && parts[parts.len() - 2].len() <= 3 {
        3
    } else {
        2
    };
    parts[parts.len().saturating_sub(n)..].join(".")
}

/// True when a and b differ by one letter changed, added or removed.
pub fn one_edit(a: &str, b: &str) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a == b || a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    if a.len() == b.len() {
        return a.iter().zip(&b).filter(|(x, y)| x != y).count() == 1;
    }
    let (a, b) = if a.len() > b.len() { (b, a) } else { (a, b) };
    let i = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    a[i..] == b[i + 1..]
}

/// A known domain this one imitates: one letter off, or written in other scripts (xn--).
pub fn lookalike(domain: &str, known: &HashSet<String>) -> Option<String> {
    let base = base_domain(domain);
    if known.contains(&base) {
        return None;
    }
    if domain.contains("xn--") {
        return Some(format!("{domain} is written in another script (punycode)"));
    }
    let mut known: Vec<&String> = known.iter().collect();
    known.sort();
    known
        .into_iter()
        .find(|k| k.chars().count() >= 6 && one_edit(&base, k))
        .map(|k| format!("{base} looks like {k}"))
}

/// Why Gmail's own checks failed for this mail, or None (only mx.google.com's results).
pub fn authentication(results: &[String]) -> Option<String> {
    for h in results {
        let h = h.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        if !h.starts_with("mx.google.com") {
            continue;
        }
        let re = fancy_regex::Regex::new(r"\b(spf|dkim|dmarc)=(\w+)").expect("a fixed regex");
        let mut r: HashMap<String, String> = HashMap::new();
        for c in re.captures_iter(h.as_str()).flatten() {
            r.insert(c[1].to_string(), c[2].to_string());
        }
        if r.get("dmarc").map(String::as_str) == Some("fail") {
            return Some("DMARC failed (the sender's domain says it didn't send it)".into());
        }
        if let Some(spf) = r.get("spf").filter(|s| matches!(s.as_str(), "fail" | "softfail"))
            && r.get("dkim").map(String::as_str) != Some("pass")
        {
            return Some(format!("SPF {spf} and no DKIM signature that passed"));
        }
    }
    None
}

/// The address a From header is from, lowercase ("" for none).
pub fn address(from: &str) -> String {
    let raw = format!("From: {from}\n");
    mailparse::parse_header(raw.as_bytes())
        .ok()
        .and_then(|(h, _)| mailparse::addrparse_header(&h).ok())
        .and_then(|l| {
            l.into_inner().into_iter().find_map(|a| match a {
                mailparse::MailAddr::Single(s) => Some(s.addr),
                mailparse::MailAddr::Group(g) => g.addrs.into_iter().next().map(|s| s.addr),
            })
        })
        .unwrap_or_default()
        .to_lowercase()
}

/// A From header as Python's email showed it: the name as written (its encoded words decoded,
/// its quotes off), quoted again only when it must be (it has one of ()<>@,;:\".[]), then the
/// address in angle brackets.
pub fn display(from: &str) -> String {
    // Unfolded, as Python reads a header: the line breaks out, the spaces as they are.
    let from = from.replace(['\r', '\n'], "").trim().to_string();
    let Some((name, rest)) = from.rsplit_once('<').filter(|(_, r)| r.ends_with('>')) else {
        return from;
    };
    let mut name = name.trim().to_string();
    if name.len() >= 2 && name.starts_with('"') && name.ends_with('"') {
        // Its quoted pairs (\x) as the characters they stand for.
        let mut plain = String::new();
        let mut chars = name[1..name.len() - 1].chars();
        while let Some(c) = chars.next() {
            plain.push(if c == '\\' { chars.next().unwrap_or(c) } else { c });
        }
        name = plain;
    } else {
        // Unquoted, its words are words: one space between them.
        // ASCII whitespace only: a no-break space is part of the name, as Python had it.
        name = name
            .split([' ', '\t'])
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
    }
    if name.is_empty() {
        return rest.trim_end_matches('>').to_string();
    }
    if name.chars().any(|c| "()<>@,;:\\\".[]".contains(c)) {
        name = format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""));
    }
    format!("{name} <{rest}")
}

/// Whether a From header is this address, or an address at this @domain: exactly.
pub fn sent_by(who: &str, from: Option<&str>) -> bool {
    let addr = address(from.unwrap_or(""));
    match who.strip_prefix('@') {
        Some(domain) => addr.rsplit_once('@').is_some_and(|(_, d)| d == domain),
        None => !addr.is_empty() && addr == who,
    }
}

/// bogofilter's verdict, S (spam), H or U (unsure), and its score; None until it has learned.
fn bogofilter(path: &std::path::Path) -> Option<(String, f64)> {
    let counts = std::fs::read_to_string(wordlist().join("counts")).ok()?;
    let n: Vec<usize> = counts.split_whitespace().filter_map(|x| x.parse().ok()).collect();
    if n.len() < 2 || n[0] < TRAIN_MIN.0 || n[1] < TRAIN_MIN.1 || !crate::archive::which("bogofilter") {
        return None;
    }
    let out = Command::new("bogofilter")
        .arg("-d")
        .arg(wordlist())
        .args(["-T", "-I"])
        .arg(path)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut w = text.split_whitespace();
    Some((w.next()?.to_string(), w.next()?.parse().ok()?))
}

fn filter_config() -> HashMap<String, String> {
    std::fs::read_to_string(filter_path())
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let l = l.split('#').next()?.trim();
            let (k, v) = l.split_once(char::is_whitespace)?;
            Some((k.to_string(), v.trim().to_string()))
        })
        .collect()
}

/// The mail's text for the language model: its plain text, else its HTML without the markup.
fn plain_text(m: &ParsedMail, limit: usize) -> String {
    let mut leaves = vec![];
    mail::leaves(m, &mut leaves);
    let pick = |t: &str| {
        leaves
            .iter()
            .copied()
            .find(|p| p.ctype.mimetype == t && !mail::is_attachment(p))
    };
    let Some(body) = pick("text/plain").or_else(|| pick("text/html")) else {
        return String::new();
    };
    let mut text = body.get_body().unwrap_or_default();
    if body.ctype.mimetype == "text/html" {
        let scripts = fancy_regex::Regex::new(r"(?is)<(style|script)\b.*?</\1>").expect("a fixed regex");
        let tags = fancy_regex::Regex::new(r"<[^>]+>").expect("a fixed regex");
        text = tags
            .replace_all(&scripts.replace_all(&text, " "), " ")
            .into_owned();
    }
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect()
}

/// The language model's verdict: (spam?, its reason), or None when it can't say.
fn ask_model(conf: &HashMap<String, String>, m: &ParsedMail) -> Option<(bool, String)> {
    let h = |k: &str| m.headers.get_first_value(k).unwrap_or_default();
    let prompt = format!(
        "Is this email spam, phishing or a scam? Cold sales outreach counts as spam. Newsletters and \
         notifications the recipient signed up for do not. Answer with SPAM or OK, then a short reason, \
         on one line.\n\nFrom: {}\nSubject: {}\n\n{}",
        h("From"),
        h("Subject"),
        plain_text(m, 3000)
    );
    let body = json!({"model": conf.get("llm-model").cloned().unwrap_or_default(), "temperature": 0,
                      "messages": [{"role": "user", "content": prompt}]});
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(60)))
        .build()
        .into();
    let answer = agent
        .post(&conf["llm-url"])
        .header("Content-Type", "application/json")
        .send(body.to_string().as_bytes())
        .ok()
        .and_then(|mut r| r.body_mut().read_to_string().ok())
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["choices"][0]["message"]["content"].as_str().map(String::from));
    let Some(answer) = answer else {
        eprintln!("deck-mail: filter: the language model didn't answer");
        return None;
    };
    let think = fancy_regex::Regex::new(r"(?s)<think>.*?</think>").expect("a fixed regex");
    let answer = think.replace_all(&answer, "").trim().to_string();
    let (word, rest) = answer.split_once(char::is_whitespace).unwrap_or((&answer, ""));
    let word = word.trim_matches(['.', ':', ',']).to_uppercase();
    matches!(word.as_str(), "SPAM" | "OK").then(|| (word == "SPAM", rest.trim().to_string()))
}

/// The recent verdicts, by message: why each was screened or suspect (`why`, for the view).
pub fn log(update: Option<Map<String, Value>>) -> Map<String, Value> {
    let mut log: Map<String, Value> = std::fs::read(log_path())
        .ok()
        .and_then(|d| serde_json::from_slice(&d).ok())
        .unwrap_or_default();
    if let Some(u) = update {
        log.extend(u);
        let cut = now() - 90.0 * 86400.0;
        log.retain(|_, v| v["time"].as_f64().unwrap_or(0.0) > cut);
        let _ = paths::write(
            &log_path(),
            serde_json::to_string_pretty(&log).unwrap_or_default().as_bytes(),
            0o644,
        );
    }
    log
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// What a new mail gets: (from a new sender, the reasons it's suspect). `bogo` is asked only for
/// a sender not allowed, `model` only when nothing else decided about a new sender.
pub fn judge(
    rule: Option<&str>,
    known: bool,
    checks: Vec<String>,
    bogo: &mut dyn FnMut() -> Option<(String, f64)>,
    model: &mut dyn FnMut() -> Option<(bool, String)>,
) -> (bool, Vec<String>) {
    let new_sender = rule != Some("allow") && !known;
    let mut reasons = checks;
    // An allowed sender's mail is theirs whatever its words: bogofilter isn't asked. A forged
    // From still fails DMARC.
    let verdict = if rule == Some("allow") { None } else { bogo() };
    if let Some((v, score)) = &verdict
        && v == "S"
    {
        reasons.push(format!("bogofilter: spam ({score:.2})"));
    }
    let unsure = rule != Some("allow") && verdict.as_ref().is_none_or(|(v, _)| v == "U");
    if reasons.is_empty()
        && new_sender
        && unsure
        && let Some((true, why)) = model()
    {
        reasons.push(format!(
            "language model: {}",
            if why.is_empty() { "spam" } else { &why }
        ));
    }
    (new_sender, reasons)
}

fn screener_start() -> Result<u64> {
    let f = paths::state().join("screener-start");
    if !f.exists() {
        paths::write(&f, format!("{}\n", now() as u64).as_bytes(), 0o600)?;
    }
    Ok(std::fs::read_to_string(&f)?.trim().parse()?)
}

fn addresses(output: &str, query: &str) -> Result<HashSet<String>> {
    let out = Command::new("notmuch")
        .args([
            "address",
            "--format=json",
            &format!("--output={output}"),
            "--deduplicate=address",
            query,
        ])
        .stdin(Stdio::null())
        .output()?;
    let v: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap_or_default();
    Ok(v.iter()
        .filter_map(|x| x["address"].as_str())
        .filter(|a| !a.is_empty())
        .map(str::to_lowercase)
        .collect())
}

/// Everyone you wrote to, and the senders of mail you kept from before the screener.
fn known_senders() -> Result<HashSet<String>> {
    // The Date header is the sender's to write: mail the screener has seen doesn't count, however
    // old it says it is.
    let mut known = addresses("recipients", "tag:sent")?;
    known.extend(addresses(
        "sender",
        &format!(
            "date:..@{} and not tag:deleted and not tag:spam and not tag:new and not tag:screener and not tag:suspect",
            screener_start()?
        ),
    )?);
    Ok(known)
}

/// The first file of a message.
pub fn message_file(mid: &str) -> Option<PathBuf> {
    let out = Command::new("notmuch")
        .args([
            "search",
            "--exclude=false",
            "--output=files",
            "--duplicate=1",
            &notmuch::id_term(mid),
        ])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
}

/// `filter [--query Q]`: screens new inbox mail and looks for spam in it.
pub fn filter_new(query: Option<&str>) -> Result<i32> {
    let query = query.unwrap_or("tag:new and tag:inbox and not tag:sent and not tag:draft");
    let ids = notmuch::messages(&format!("({query}) and not tag:deleted and not tag:spam"))?;
    if ids.is_empty() {
        return Ok(0);
    }
    let own: HashSet<String> = setup::accounts()?
        .into_iter()
        .map(|a| a.address.to_lowercase())
        .collect();
    let rules = rules();
    let known = known_senders()?;
    let bases: HashSet<String> = known
        .iter()
        .chain(&own)
        .map(|a| base_domain(a.rsplit_once('@').map_or(a.as_str(), |(_, d)| d)))
        .collect();
    let conf = filter_config();
    let max: usize = conf.get("llm-max").and_then(|m| m.parse().ok()).unwrap_or(5);
    let (mut asked, mut batch, mut found) = (0, vec![], Map::new());
    for mid in &ids {
        let Some(path) = message_file(mid) else { continue };
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let Ok(m) = mailparse::parse_mail(&bytes) else {
            continue;
        };
        let addr = address(&m.headers.get_first_value("From").unwrap_or_default());
        if addr.is_empty() || own.contains(&addr) {
            continue;
        }
        let rule = rule_for(&rules, &addr);
        if rule == Some("block") {
            batch.push(format!("+deleted -- {}", notmuch::id_term(mid)));
            found.insert(
                mid.clone(),
                json!({"time": now(), "sender": addr, "blocked": true, "reasons": []}),
            );
            continue;
        }
        let domain = addr.rsplit_once('@').map_or("", |(_, d)| d);
        let results: Vec<String> = m.headers.get_all_values("Authentication-Results");
        let checks: Vec<String> = [authentication(&results), lookalike(domain, &bases)]
            .into_iter()
            .flatten()
            .collect();
        let mut bogo = || bogofilter(&path);
        let mut model = || {
            if conf.contains_key("llm-url") && asked < max {
                asked += 1;
                ask_model(&conf, &m)
            } else {
                None
            }
        };
        let (new_sender, reasons) = judge(rule, known.contains(&addr), checks, &mut bogo, &mut model);
        if new_sender {
            batch.push(format!("+screener -- {}", notmuch::id_term(mid)));
        }
        if !reasons.is_empty() {
            batch.push(format!("+suspect -- {}", notmuch::id_term(mid)));
        }
        if new_sender || !reasons.is_empty() {
            found.insert(
                mid.clone(),
                json!({"time": now(), "sender": addr, "new-sender": new_sender, "reasons": reasons}),
            );
        }
    }
    notmuch::tag_batch(&batch)?;
    if !found.is_empty() {
        let count = |f: &dyn Fn(&Value) -> bool| found.values().filter(|v| f(v)).count();
        println!(
            "deck-mail: filter: {} from new senders, {} suspect, {} blocked",
            count(&|v| v["new-sender"].as_bool() == Some(true)),
            count(&|v| v["reasons"].as_array().is_some_and(|r| !r.is_empty())),
            count(&|v| v["blocked"].as_bool() == Some(true))
        );
        log(Some(found));
    }
    Ok(0)
}

/// Teaches bogofilter again, from scratch: spam is what you or Gmail called spam; the rest is
/// mail you kept (not deleted, not screened or suspect, not your own). Once a day from sync.
pub fn train(force: bool) -> Result<i32> {
    if !crate::archive::which("bogofilter") {
        eprintln!("deck-mail: filter: bogofilter isn't installed (mail-filter/bogofilter)");
        return Ok(1);
    }
    let stamp = wordlist().join("counts");
    let fresh = std::fs::metadata(&stamp)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok());
    if !force && fresh.is_some_and(|age| age.as_secs() < TRAIN_EVERY) {
        return Ok(0);
    }
    let files = |query: &str| -> Result<Vec<String>> {
        let out = Command::new("notmuch")
            .args([
                "search",
                "--exclude=false",
                "--output=files",
                "--duplicate=1",
                "--sort=newest-first",
            ])
            .arg(format!("--limit={TRAIN_LIMIT}"))
            .arg(query)
            .stdin(Stdio::null())
            .output()?;
        if !out.status.success() {
            bail!("notmuch search failed");
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect())
    };
    let spam = files("tag:spam")?;
    let ham = files(
        "not tag:spam and not tag:deleted and not tag:screener and not tag:suspect and not tag:sent and not tag:draft and not tag:new",
    )?;
    let tmp = wordlist().with_file_name("bogofilter.new");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp)?;
    for (flag, group) in [("-s", &spam), ("-n", &ham)] {
        for chunk in group.chunks(500) {
            let ok = Command::new("bogofilter")
                .arg("-d")
                .arg(&tmp)
                .args([flag, "-B"])
                .args(chunk)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()?;
            if !ok.success() {
                bail!("bogofilter failed to learn");
            }
        }
    }
    std::fs::write(tmp.join("counts"), format!("{} {}\n", spam.len(), ham.len()))?;
    let old = wordlist().with_file_name("bogofilter.old");
    let _ = std::fs::remove_dir_all(&old);
    if wordlist().exists() {
        std::fs::rename(wordlist(), &old)?;
    }
    std::fs::rename(&tmp, wordlist())?;
    let _ = std::fs::remove_dir_all(&old);
    let ready = spam.len() >= TRAIN_MIN.0 && ham.len() >= TRAIN_MIN.1;
    println!(
        "deck-mail: filter: bogofilter learned from {} spam and {} other mails{}",
        spam.len(),
        ham.len(),
        if ready {
            String::new()
        } else {
            format!(
                "; it gives verdicts from {} spam and {} other",
                TRAIN_MIN.0, TRAIN_MIN.1
            )
        }
    );
    Ok(0)
}

/// The query's messages (ids) that `who` sent. notmuch's from: finds the words anywhere in From,
/// in longer addresses, other domains and names too: each mail's own From decides.
pub fn from_sender(who: &str, query: &str) -> Result<Vec<String>> {
    Ok(notmuch::show(query)?
        .into_iter()
        .filter(|m| sent_by(who, m.headers.get("From").and_then(Value::as_str)))
        .map(|m| m.id)
        .collect())
}

/// `screener allow|block|forget ADDRESS`: the sender's line in the senders file, and their mail
/// tagged to match. Prints what it tagged as JSON ([change, [ids]] pairs), for the view's undo.
pub fn screener(args: &[String]) -> Result<i32> {
    let args = crate::operands(args, &[]).1;
    let ok = args.len() == 2
        && matches!(args[0].as_str(), "allow" | "block" | "forget")
        && args[1].contains('@')
        && !args[1].chars().any(|c| c.is_whitespace() || "\"()".contains(c));
    if !ok {
        bail!("screener allow|block|forget ADDRESS|@DOMAIN");
    }
    let (kind, who) = (args[0].as_str(), args[1].to_lowercase());
    let text = std::fs::read_to_string(senders_path()).unwrap_or_else(|_| SENDERS_EXAMPLE.into());
    let mut lines: Vec<String> = text
        .lines()
        .filter(|l| l.split('#').next().unwrap_or("").split_whitespace().nth(1) != Some(who.as_str()))
        .map(String::from)
        .collect();
    if kind != "forget" {
        lines.push(format!("{kind} {who}"));
    }
    paths::write(&senders_path(), (lines.join("\n") + "\n").as_bytes(), 0o644)?;
    let q = format!("from:{}", who.trim_start_matches('@'));
    let changes: Vec<(&str, String)> = match kind {
        "allow" => vec![
            ("-screener", format!("{q} and tag:screener")),
            ("-suspect", format!("{q} and tag:suspect")),
        ],
        "block" => vec![("+deleted", format!("{q} and tag:inbox and not tag:deleted"))],
        _ => vec![],
    };
    let mut done = vec![];
    for (change, query) in changes {
        let ids = from_sender(&who, &query)?;
        notmuch::tag_batch(
            &ids.iter()
                .map(|m| format!("{change} -- {}", notmuch::id_term(m)))
                .collect::<Vec<_>>(),
        )?;
        done.push(json!([change, ids]));
    }
    println!("{}", Value::Array(done));
    Ok(0)
}

/// `why ID…`: why these messages were screened or are suspect, as JSON, for the view.
pub fn why(args: &[String]) -> Result<i32> {
    let (log, rules) = (log(None), rules());
    let out: Vec<Value> = crate::operands(args, &[])
        .1
        .iter()
        .filter_map(|mid| {
            let e = log.get(mid)?;
            let sender = e["sender"].as_str().unwrap_or("");
            Some(json!({"message": mid, "sender": sender, "new-sender": e["new-sender"].as_bool().unwrap_or(false),
                        "reasons": e.get("reasons").cloned().unwrap_or(json!([])), "rule": rule_for(&rules, sender)}))
        })
        .collect();
    println!("{}", Value::Array(out));
    Ok(0)
}

/// %XX decoded; `+` a space only in a query's values (`form`), as Python's parse_qs and unquote.
fn percent_decode(s: &str, form: bool) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (vec![], 0);
    while i < b.len() {
        let hex = b
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (b[i], hex) {
            (b'%', Some(v)) => {
                out.push(v);
                i += 3;
            }
            (b'+', _) if form => {
                out.push(b' ');
                i += 1;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// How a List-Unsubscribe header lets you leave the list.
pub fn unsubscribe_info(list: &str, post: &str, from: &str) -> Value {
    let joined = list.split_whitespace().collect::<Vec<_>>().join(" ");
    let targets: Vec<&str> = joined
        .split('<')
        .skip(1)
        .filter_map(|t| t.split_once('>').map(|(x, _)| x))
        .collect();
    let one_click = post.to_lowercase().contains("list-unsubscribe=one-click");
    let https: Vec<&str> = targets
        .iter()
        .copied()
        .filter(|t| t.to_lowercase().starts_with("https://"))
        .collect();
    let mailto: Vec<&str> = targets
        .iter()
        .copied()
        .filter(|t| t.to_lowercase().starts_with("mailto:"))
        .collect();
    let mut info = if let (Some(h), true) = (https.first(), one_click) {
        json!({"method": "one-click", "target": h})
    } else if let Some(m) = mailto.first() {
        let rest = &m[7..];
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        let param = |k: &str| {
            query.split('&').find_map(|p| {
                p.split_once('=')
                    .filter(|(x, _)| x.eq_ignore_ascii_case(k))
                    .map(|(_, v)| percent_decode(v, true))
            })
        };
        json!({"method": "mailto", "target": percent_decode(path, false),
               "subject": param("subject").unwrap_or_else(|| "unsubscribe".into()), "body": param("body").unwrap_or_default()})
    } else if let Some(h) = https.first() {
        json!({"method": "link", "target": h})
    } else {
        json!({"method": "none", "target": ""})
    };
    let target = info["target"].as_str().unwrap_or("").to_string();
    let host = target
        .split_once("://")
        .map(|(_, r)| r.split(['/', '?', '#', ':']).next().unwrap_or("").to_lowercase())
        .unwrap_or_else(|| {
            target
                .rsplit_once('@')
                .map_or(target.clone(), |(_, d)| d.to_string())
        });
    info["host"] = json!(host);
    info["sender"] = json!(from);
    info
}

/// `unsubscribe [--check] ID`: how the mail lets you leave its list, as JSON: one-click (RFC
/// 8058, an HTTPS POST made here without --check), mailto (a mail to write), link (a page to open)
/// or none.
pub fn unsubscribe(args: &[String]) -> Result<i32> {
    let (check, args) = crate::operands(args, &["--check"]);
    if args.len() != 1 {
        bail!("unsubscribe [--check] MESSAGE-ID");
    }
    let path = message_file(&args[0]).with_context(|| format!("no message {}", args[0]))?;
    let bytes = std::fs::read(&path)?;
    let m = mailparse::parse_mail(&bytes)?;
    let h = |k: &str| m.headers.get_all_values(k).join(" ");
    let mut info = unsubscribe_info(
        &h("List-Unsubscribe"),
        &h("List-Unsubscribe-Post"),
        &display(&m.headers.get_first_value("From").unwrap_or_default()),
    );
    if !check.is_empty() || info["method"] != "one-click" {
        println!("{info}");
        return Ok(0);
    }
    let target = info["target"].as_str().unwrap_or("").to_string();
    let host = info["host"].as_str().unwrap_or("").to_string();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(std::time::Duration::from_secs(30)))
        .build()
        .into();
    let status = agent
        .post(&target)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(&b"List-Unsubscribe=One-Click"[..])
        .with_context(|| format!("unsubscribing at {host} failed"))?
        .status()
        .as_u16();
    info["status"] = json!(status);
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths::state().join("unsubscribed.log"))?;
    writeln!(
        f,
        "{}\t{status}\t{}\t{host}",
        chrono::Local::now().format("%F %T"),
        info["sender"].as_str().unwrap_or("")
    )?;
    if !(200..300).contains(&status) {
        bail!("{host} answered {status}");
    }
    println!("{info}");
    Ok(0)
}

/// `top [N] [query]`: the N most frequent senders, sender domains and subjects.
pub fn top(args: &[String]) -> Result<i32> {
    let mut args = crate::operands(args, &[]).1;
    let n: usize = match args.first().and_then(|a| a.parse().ok()) {
        Some(n) => {
            args.remove(0);
            n
        }
        None => 50,
    };
    let query = if args.is_empty() {
        "not tag:sent".to_string()
    } else {
        args.join(" ")
    };
    let out = Command::new("notmuch")
        .args([
            "show",
            "--format=json",
            "--body=false",
            "--entire-thread=false",
            "--",
        ])
        .arg(&query)
        .output()?;
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    let mut messages = vec![];
    fn walk<'a>(v: &'a Value, out: &mut Vec<&'a Value>) {
        match v {
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            Value::Object(o) if o.contains_key("headers") => out.push(v),
            _ => {}
        }
    }
    walk(&v, &mut messages);
    let prefix =
        fancy_regex::Regex::new(r"(?i)^\s*((re|fwd?|aw|wg|sv)(\[\d+\])?:\s*)+").expect("a fixed regex");
    let digits = fancy_regex::Regex::new(r"\d+").expect("a fixed regex");
    let kinds = ["senders", "sender domains", "subjects"];
    let mut counts: BTreeMap<&str, HashMap<String, (usize, i64, usize)>> = BTreeMap::new();
    for (order, m) in messages.iter().enumerate() {
        let h = &m["headers"];
        let addr = address(h["From"].as_str().unwrap_or(""));
        // Re:/Fwd: (and their German, Nordic forms) off, numbers as #: "Invoice 1234" and
        // "Invoice 1240" are one subject.
        let subject = prefix
            .replace(h["Subject"].as_str().unwrap_or(""), "")
            .into_owned();
        let subject: String = digits
            .replace_all(&subject.split_whitespace().collect::<Vec<_>>().join(" "), "#")
            .chars()
            .take(80)
            .collect();
        let domain = addr
            .rsplit_once('@')
            .map_or(String::new(), |(_, d)| d.to_string());
        let when = m["timestamp"].as_i64().unwrap_or(0);
        for (kind, key) in [
            ("senders", format!("from:{addr}")),
            ("sender domains", format!("from:{domain}")),
            ("subjects", subject.clone()),
        ] {
            let e = counts
                .entry(kind)
                .or_default()
                .entry(key)
                .or_insert((0, 0, order));
            e.0 += 1;
            e.1 = e.1.max(when);
        }
    }
    for kind in kinds {
        println!(
            "# the {n} most frequent {kind}: messages, newest (month), {}",
            if kind == "subjects" {
                "subject, numbers as #"
            } else {
                "notmuch search"
            }
        );
        let mut rows: Vec<(&String, &(usize, i64, usize))> =
            counts.get(kind).map(|c| c.iter().collect()).unwrap_or_default();
        // As Counter.most_common: by count, ties in the order first seen.
        rows.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(a.1.2.cmp(&b.1.2)));
        for (key, (k, when, _)) in rows.into_iter().take(n) {
            let month = chrono::DateTime::from_timestamp(*when, 0)
                .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m").to_string())
                .unwrap_or_default();
            println!("{k:6}  {month}  {key}");
        }
        println!();
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_letter_off() {
        assert!(one_edit("example.org", "exemple.org"));
        assert!(one_edit("example.org", "exampl.org"));
        assert!(one_edit("example.org", "examplee.org"));
        assert!(one_edit("xexample.org", "example.org"));
        assert!(!one_edit("example.org", "example.org"));
        assert!(!one_edit("example.org", "exmaple.org"));
        assert!(!one_edit("example.org", "example.org.uk"));
        assert!(!one_edit("abc", "xyz"));
    }

    #[test]
    fn lookalikes() {
        let known: HashSet<String> = ["example.org", "ab.io"].map(String::from).into();
        assert_eq!(lookalike("example.org", &known), None);
        assert_eq!(lookalike("mail.example.org", &known), None);
        assert_eq!(
            lookalike("examp1e.org", &known).as_deref(),
            Some("examp1e.org looks like example.org")
        );
        assert_eq!(
            lookalike("mail.exampl.org", &known).as_deref(),
            Some("exampl.org looks like example.org")
        );
        assert!(
            lookalike("xn--exmple-cua.org", &known)
                .unwrap()
                .contains("punycode")
        );
        assert_eq!(lookalike("ac.io", &known), None);
        assert_eq!(lookalike("unrelated.example", &known), None);
    }

    #[test]
    fn rules_and_their_order() {
        let r = Rules {
            allow: ["ann@x.example", "@y.example"].map(String::from).into(),
            block: ["@x.example", "bob@y.example"].map(String::from).into(),
        };
        assert_eq!(rule_for(&r, "ann@x.example"), Some("allow"));
        assert_eq!(rule_for(&r, "mary.ann@x.example"), Some("block"));
        assert_eq!(rule_for(&r, "bob@y.example"), Some("block"));
        assert_eq!(rule_for(&r, "eve@y.example"), Some("allow"));
        assert_eq!(rule_for(&r, "ann@sub.x.example"), None);
        assert_eq!(rule_for(&r, "ann@z.example"), None);
        assert_eq!(
            parse_rules("# rules\nallow Ann@X.example\nblock @y.example # all of them\nnonsense line here\n"),
            Rules {
                allow: ["ann@x.example".to_string()].into(),
                block: ["@y.example".to_string()].into()
            }
        );
    }

    #[test]
    fn exactly_the_sender() {
        assert!(sent_by("ann@x.example", Some("Ann <Ann@X.example>")));
        assert!(sent_by("ann@x.example", Some("ann@x.example")));
        assert!(!sent_by("ann@x.example", Some("Mary Ann <mary.ann@x.example>")));
        assert!(!sent_by("ann@x.example", Some("ann@x.example.org")));
        assert!(!sent_by(
            "ann@x.example",
            Some("\"ann@x.example\" <eve@y.example>")
        ));
        assert!(!sent_by("ann@x.example", Some("")));
        assert!(sent_by("@x.example", Some("Ann <ann@X.example>")));
        assert!(!sent_by("@x.example", Some("ann@sub.x.example")));
        assert!(!sent_by("@x.example", Some("ann@notx.example")));
        assert!(!sent_by("@x.example", Some("x.example <eve@y.example>")));
        assert!(!sent_by("@x.example", None));
    }

    #[test]
    fn judging() {
        let spam = || Some(("S".to_string(), 0.99));
        let mut asked = 0;
        let (new, reasons) = judge(
            Some("allow"),
            false,
            vec![],
            &mut || {
                asked += 1;
                spam()
            },
            &mut || None,
        );
        assert_eq!(
            (new, reasons.len(), asked),
            (false, 0, 0),
            "bogofilter isn't asked about an allowed sender"
        );
        let dmarc = authentication(&["mx.google.com; dmarc=fail".into()]).unwrap();
        let (new, reasons) = judge(Some("allow"), false, vec![dmarc], &mut spam.clone(), &mut || None);
        assert_eq!(
            (new, reasons.len()),
            (false, 1),
            "a forged allowed sender is still suspect"
        );
        let mut asked = 0;
        let (new, reasons) = judge(
            None,
            false,
            vec![],
            &mut || {
                asked += 1;
                spam()
            },
            &mut || None,
        );
        assert_eq!(
            (new, reasons, asked),
            (true, vec!["bogofilter: spam (0.99)".to_string()], 1)
        );
        let (_, reasons) = judge(None, false, vec![], &mut || None, &mut || {
            Some((true, "cold sales".into()))
        });
        assert_eq!(reasons, ["language model: cold sales"]);
        let (new, reasons) = judge(None, true, vec![], &mut || None, &mut || {
            panic!("not asked about a known sender")
        });
        assert_eq!((new, reasons.len()), (false, 0));
    }

    #[test]
    fn gmails_checks() {
        assert_eq!(authentication(&["other.example; dmarc=fail".into()]), None);
        assert!(
            authentication(&["mx.google.com;\n spf=softfail dkim=none".into()])
                .unwrap()
                .starts_with("SPF softfail")
        );
        assert_eq!(
            authentication(&["mx.google.com; spf=fail dkim=pass".into()]),
            None
        );
    }

    #[test]
    fn unsubscribing() {
        let i = unsubscribe_info(
            "<mailto:leave@list.example?subject=bye%20now>, <https://list.example/u?x=1>",
            "List-Unsubscribe=One-Click",
            "L <l@list.example>",
        );
        assert_eq!(
            (i["method"].as_str(), i["host"].as_str()),
            (Some("one-click"), Some("list.example"))
        );
        let i = unsubscribe_info(
            "<mailto:leave@list.example?subject=bye%20now>, <https://list.example/u>",
            "",
            "",
        );
        assert_eq!(
            (i["method"].as_str(), i["target"].as_str(), i["subject"].as_str()),
            (Some("mailto"), Some("leave@list.example"), Some("bye now"))
        );
        assert_eq!(i["host"], "list.example");
        assert_eq!(
            unsubscribe_info("<https://a.example/u>", "", "")["method"],
            "link"
        );
        assert_eq!(unsubscribe_info("", "", "")["method"], "none");
        // A + in the address is the address's; in the subject, a space.
        let i = unsubscribe_info("<mailto:a+b@unsub.example?subject=stop+it>", "", "");
        assert_eq!(i["target"], "a+b@unsub.example");
        assert_eq!(i["subject"], "stop it");
        assert_eq!(
            display("Fabienne\u{a0}Duerr  X <f@x.example>"),
            "Fabienne\u{a0}Duerr X <f@x.example>"
        );
        assert_eq!(
            display("\"crates.io\" <n@example.org>"),
            "\"crates.io\" <n@example.org>"
        );
        assert_eq!(display("<a@x.example>"), "a@x.example");
    }
}
