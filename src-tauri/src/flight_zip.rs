//! The results ZIP of a freecam flight: `<freecam folder>\zips\<build>-<ss or sx>-freecam-<time>.zip`.
//!
//! Every flight gets one, also a failed or cancelled one. It holds what Meridian and its runner wrote about
//! the flight, flat at the ZIP root like the Activity Kit's results ZIP, plus `build-info.json`
//! and `pc-info.json` so upload bots can tell the build and the PC. `flight_points` adds the same files for each
//! zone as the Activity Kit has for each pass. The files of the game itself
//! (its data folder, DLLs, memory dumps) stay out. Account names and the like are taken out
//! of the copies in the ZIP, because users share it.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use serde_json::{json, Value};
use zip::write::SimpleFileOptions;

const CLEANED: [&str; 6] = ["json", "jsonl", "log", "txt", "ini", "toml"];
/// Tables, which are cleaned field by field (`private_csv`).
const TABLES: [&str; 1] = ["csv"];
/// The folders of a run that are not its results: the game's own data, and on Linux the whole Windows folder of Proton
/// and the raw logs of MangoHud, whose frame times the runner has written to `frames.csv`.
const NOT_RESULTS: [&str; 8] = ["data", "proton", "mangohud", "pfx", "prefix", "drive_c", "compatdata", ".wine"];

/// Metadata placed at the root of every flight ZIP.
#[derive(Clone, Debug)]
pub(crate) struct Metadata {
    build_info: Value,
    pc_info: Value,
}

/// Where the ZIP of this flight folder goes, or where it is.
pub(crate) fn path_for(flight: &Path) -> Option<PathBuf> { path_among(flight, None) }

/// The names of the files in the folder of the ZIPs below `root`, in the order in which the folder gives them.
pub(crate) fn listed(root: &Path) -> Vec<OsString> {
    fs::read_dir(root.join("zips")).into_iter().flatten().flatten().map(|entry| entry.file_name()).collect()
}

/// `path_for`. `listed` is what `listed` gave for the folder that `flight` is in, or None to read it now. The list of
/// past flights reads it once for all of them: read anew for each flight, some hundred flights took some hundred
/// times as long as one.
pub(crate) fn path_among(flight: &Path, listed: Option<&[OsString]>) -> Option<PathBuf> {
    let folder = flight.file_name()?.to_string_lossy();
    let root = flight.parent()?;
    let zips = root.join("zips");
    // The ZIPs of Meridian v0.3 have the name of the flight folder.
    let older = zips.join(format!("{folder}.zip"));
    if older.is_file() { return Some(older); }
    // A build can have another name in its ZIP (`named_like_its_release`), but only one flight begins in a second.
    if let Some(ending) = zip_name(&folder).and_then(|name| name.rfind("-freecam-").map(|at| name[at - 3..].to_string() + ".zip")) {
        let read_now;
        let names = match listed { Some(names) => names, None => { read_now = self::listed(root); &read_now } };
        let made = names.iter().find(|name| name.to_string_lossy().ends_with(&ending));
        if let Some(made) = made { return Some(zips.join(made)); }
    }
    Some(zips.join(format!("{}.zip", zip_name(&folder).unwrap_or_else(|| folder.into_owned()))))
}

/// `larp-6a9850-ss-freecam-20261225T195847Z` for the flight folder `20261225T195847Z-larp-6a9850-series-s`: the build and
/// the console first, as in the Activity Kit's names.
fn zip_name(folder: &str) -> Option<String> {
    let (time, rest) = folder.split_once('-')?;
    let (build, console) = [("-series-s", "ss"), ("-series-x", "sx")].iter().find_map(|(ending, short)| Some((rest.strip_suffix(ending)?, *short)))?;
    (!build.is_empty()).then(|| format!("{build}-{console}-freecam-{time}"))
}

/// Writes the ZIP with `build-info.json` and `pc-info.json` for `project`, over an older one.
/// Returns its path and the files that could not be read.
pub(crate) fn write(flight: &Path, project: &Value) -> Result<(PathBuf, Vec<String>), String> {
    let metadata = metadata_for(flight, project);
    write_with(flight, &metadata)
}

fn metadata_for(flight: &Path, project: &Value) -> Metadata {
    let summary = read_json(&flight.join("freecam.json")).unwrap_or(Value::Null);
    let slug = text(&summary, "slug");
    let build_name = text(&summary, "build");
    let pc_info = serde_json::to_value(crate::pc_info::PcInfo::collect(project)).unwrap_or_else(|_| json!({}));
    // The runner takes it of the file that it is about to start.
    let result = read_json(&flight.join("measured/run/result.json")).unwrap_or(Value::Null);
    let flown = result.pointer("/build/sha256").and_then(Value::as_str).filter(|sha256| sha256.len() == 64);
    Metadata { build_info: build_info_for(project, slug, build_name, flown), pc_info }
}

fn read_json(path: &Path) -> Option<Value> {
    let raw = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}').trim()).ok()?;
    value.is_object().then_some(value)
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("").trim()
}

fn first_text<'a>(values: &[Option<&'a str>]) -> &'a str {
    values.iter().flatten().copied().map(str::trim).find(|value| !value.is_empty()).unwrap_or("")
}

fn find_by_slug<'a>(project: &'a Value, key: &str, slug: &str) -> Option<&'a Value> {
    if slug.is_empty() { return None; }
    project.get(key).and_then(Value::as_array).and_then(|items| {
        items.iter().find(|item| text(item, "slug").eq_ignore_ascii_case(slug))
    })
}

/// The build's `build-info.json`: from the kit's `work\build-info\<slug>.json`, else made from the
/// project's local build record or registry/queue entry so the metadata is always present. A build that was added as a
/// program only has no source there: then its own `BUILD.txt` says which release it is.
///
/// `flown` is the SHA-256 of the program that flew. Meridian keeps the one of the time when a program was added, and a
/// program that was built anew in its place since then flew as the old one.
pub(crate) fn build_info_for(project: &Value, slug: &str, build_name: &str, flown: Option<&str>) -> Value {
    let mut info = known_build_info(project, slug, build_name);
    let added = text(&info, "sha256").to_string();
    if let Some(flown) = flown.filter(|flown| !added.is_empty() && !added.eq_ignore_ascii_case(flown)) {
        if text(&info, "commit") == added { info["commit"] = json!(flown); }
        info["sha256"] = json!(flown);
    }
    if text(&info, "source").is_empty() {
        let exe = find_by_slug(project, "local_builds", slug).map(|local| text(local, "exe")).filter(|exe| !exe.is_empty());
        if let (Some(release), Some(info)) = (exe.and_then(|exe| release_of(Path::new(exe), flown)), info.as_object_mut()) {
            // Such as `larp-rtx-6a9850`, as the Activity Kit names the build. The site knows builds by the first part.
            let mark = slug.rsplit_once('-').map_or("", |(_, mark)| mark);
            let name = format!("{}-{mark}", release["display"].as_str().unwrap_or("")).trim_matches('-').to_string();
            info.extend(release);
            info.insert("name".to_string(), json!(name));
            info.insert("slug".to_string(), json!(name));
        }
    }
    align_for_upload(&mut info, slug);
    info
}

/// activity.wtf build ids, keyed by the site's repo path. Offline: no request to the site.
const SITE_BUILDS: &[(&str, &str)] = &[
    ("github.com/sanzaru-js/bedrock", "bedrock"),
    ("github.com/lewisdoesstuff/qfv", "qfv"),
    ("github.com/2archiver/shiraz", "shiraz"),
    ("git.gtahub.st/larp-more-better/larp-more-better", "larp-more-better"),
    ("git.gtahub.st/clemesbot1/vodka-continued", "vodka-continued"),
    ("github.com/nebulabeta/nebulalauncher", "nebula"),
    ("git.gtahub.st/canigia/vicebar", "vicebar"),
    ("github.com/dagorhir-larpiest/dagorhir", "dagorhir"),
    ("github.com/faelsemw/rafx-nvidia", "rafx"),
    ("github.com/cixxwastaken/larp-rtx", "larp-rtx"),
    ("github.com/motherforge/mothercore", "mothercore"),
    ("github.com/shadder6/shadder", "shadder"),
    ("github.com/funkyraptorzz/funk-larp", "funk"),
    ("github.com/recompdev/tequila", "tequila"),
    ("git.gtahub.st/github/recompdev--tequila", "tequila"),
    ("github.com/hellzyeahh/pegasusvi", "pegasus"),
    ("github.com/ka1qux/clancy-larp", "clancy-larp"),
    ("github.com/gamingwithhomie/larp", "larpcity"),
    ("oceanport.site/spayco/oceandrive", "oceandrive"),
    ("github.com/kaix777/kaixabank", "kaixabank"),
    ("github.com/lobomfz/victory-xmem", "victory-xmem"),
    ("git.gtahub.st/proneon/vertex", "vertex"),
    ("github.com/scikuvrc/project-luna", "luna"),
    ("github.com/vi-gilante/vigilante", "vigilante"),
    ("github.com/bvtterfvcker/vicious-cycle", "vicious"),
    ("git.gtahub.st/internalexe/coroq", "coroq"),
    ("github.com/mahanytt/victory-ma", "victory-ma"),
    ("github.com/redlightdown/vividia", "vividia"),
    ("github.com/androtim/minixs", "minixs"),
    ("github.com/larpalpatin/larpception", "larpception"),
    ("git.gtahub.st/trustno1/darner", "darner"),
    ("github.com/reterrydavis/revictory", "revictory"),
    ("github.com/ricerboy/dropitlikeitshot", "dilih"),
    ("github.com/fxceless/victory-fork", "hyphen"),
    ("github.com/dasidk/bandaid", "bandaid"),
    ("git.gtahub.st/mreikka/jaxe", "jaxe"),
    ("github.com/masterprogramx/valkyrie", "valkyrie"),
    ("git.leonida.now/leonida/mandy", "mandy"),
    ("github.com/tshadofr/leila", "leila"),
    ("github.com/lmaoroflexe/victory-lowmem", "victory-lowmem"),
    ("gitgud.io/jrjy3/revive", "revive"),
    ("github.com/oberon-gg/miranda", "miranda"),
    ("github.com/fauxn9/project-echidna", "project-echidna"),
    ("github.com/readmet3xt-lab/foxhound", "foxhound"),
    ("github.com/imtaneax/victory-rtx3050-4gb", "victory-rtx3050-4gb"),
];

const SITE_ALIASES: &[(&str, &str)] = &[
    ("rafx-nvidia", "rafx"),
    ("recompdev--tequila", "tequila"),
    ("funk-larp", "funk"),
    ("nebulalauncher", "nebula"),
    ("pegasusvi", "pegasus"),
    ("vicious-cycle", "vicious"),
    ("dropitlikeitshot", "dilih"),
    ("victory-fork", "hyphen"),
    ("project-luna", "luna"),
    ("project-echidna", "project-echidna"),
];

fn repo_key(source: &str) -> String {
    let trimmed = source.trim().trim_end_matches('/').trim_end_matches(".git");
    let without = trimmed.split_once("://").map(|(_, rest)| rest).unwrap_or(trimmed);
    without.trim_start_matches("www.").to_ascii_lowercase()
}

fn strip_hash_suffix(name: &str) -> &str {
    name.rsplit_once('-').filter(|(_, mark)| mark.len() == 6 && mark.chars().all(|c| c.is_ascii_hexdigit())).map(|(base, _)| base).unwrap_or(name)
}

fn site_id_from_label(label: &str) -> Option<&'static str> {
    let key = strip_hash_suffix(label.trim()).to_ascii_lowercase();
    if key.is_empty() { return None; }
    SITE_BUILDS.iter().find(|(_, id)| *id == key).map(|(_, id)| *id)
        .or_else(|| SITE_ALIASES.iter().find(|(alias, _)| *alias == key).map(|(_, id)| *id))
        .or_else(|| key.rsplit_once("--").and_then(|(_, tail)| SITE_BUILDS.iter().find(|(_, id)| *id == tail).map(|(_, id)| *id)))
}

fn site_id_of(info: &Value, slug: &str) -> String {
    let source = repo_key(text(info, "source"));
    if let Some((_, id)) = SITE_BUILDS.iter().find(|(repo, _)| source == *repo || source.ends_with(&format!("/{repo}"))) {
        return (*id).to_string();
    }
    if let Some(tail) = source.rsplit('/').next().filter(|tail| !tail.is_empty()) {
        if let Some(id) = site_id_from_label(tail) { return id.to_string(); }
    }
    for label in [text(info, "site_id"), text(info, "name"), text(info, "display"), text(info, "slug"), slug] {
        if let Some(id) = site_id_from_label(label) { return id.to_string(); }
    }
    let fallback = strip_hash_suffix(if slug.is_empty() { text(info, "name") } else { slug });
    if fallback.is_empty() { "unknown".to_string() } else { fallback.to_ascii_lowercase() }
}

fn clean_version(version: &str) -> String {
    let mut value = version.trim();
    for prefix in ["refs/tags/", "refs-tags-", "refs/heads/", "refs-heads-"] {
        if let Some(rest) = value.strip_prefix(prefix) { value = rest; }
    }
    value.trim().to_string()
}

fn upload_stem(site_id: &str, version: &str) -> String {
    let version = clean_version(version);
    let hex = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_ascii_hexdigit());
    let real = !version.is_empty()
        && !matches!(version.to_ascii_lowercase().as_str(), "latest" | "main" | "master" | "local" | "head")
        && !(version.len() >= 7 && hex(&version));
    if !real { return site_id.to_string(); }
    let clean: String = version.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' }).collect();
    let clean = clean.trim_matches('-');
    if clean.is_empty() || clean.eq_ignore_ascii_case(site_id) { site_id.to_string() }
    else if clean.to_ascii_lowercase().starts_with(&format!("{}-", site_id.to_ascii_lowercase())) { clean.to_string() }
    else { format!("{site_id}-{clean}") }
}

fn align_for_upload(info: &mut Value, slug: &str) {
    let site = site_id_of(info, slug);
    let version = clean_version(text(info, "version"));
    if let Some(obj) = info.as_object_mut() {
        if obj.get("slug").and_then(Value::as_str).unwrap_or("").trim().is_empty() && !slug.is_empty() {
            obj.insert("slug".to_string(), json!(slug));
        }
        obj.insert("site_id".to_string(), json!(site));
        if !version.is_empty() { obj.insert("version".to_string(), json!(version)); }
    }
}

/// The release that `BUILD.txt` names, in the folder of the build's program or the one above. The file counts only when it
/// has the SHA-256 of exactly this program, so it cannot be of another version. `flown` is as in `build_info_for`: the
/// file at `exe` can be a newer one by now.
fn release_of(exe: &Path, flown: Option<&str>) -> Option<serde_json::Map<String, Value>> {
    let note = exe.ancestors().skip(1).take(2).find_map(|dir| fs::read_to_string(dir.join("BUILD.txt")).ok())?;
    let sha256 = flown.map_or_else(|| crate::sha256_file(exe), str::to_string);
    if sha256.len() != 64 || !note.to_ascii_lowercase().contains(&sha256.to_ascii_lowercase()) { return None; }
    let source = regex::Regex::new(r"https://github\.com/[A-Za-z0-9_.-]+/([A-Za-z0-9_-]+)").ok()?.captures(&note)?;
    let line = |key: &str| note.lines().find_map(|line| line.trim().strip_prefix(key)).map(str::trim).filter(|value| !value.is_empty());
    let mut found = serde_json::Map::new();
    found.insert("source".to_string(), json!(&source[0]));
    found.insert("display".to_string(), json!(&source[1]));
    found.insert("version".to_string(), json!(line("Tag:")?));
    if let Some(commit) = line("Commit:") { found.insert("commit".to_string(), json!(commit)); }
    found.insert("sha256".to_string(), json!(sha256));
    Some(found)
}

fn known_build_info(project: &Value, slug: &str, build_name: &str) -> Value {
    let work = crate::work_dir(project);
    if !slug.is_empty() && !work.as_os_str().is_empty() {
        let path = work.join("build-info").join(format!("{}.json", crate::safe_names::for_path(slug)));
        if let Some(info) = read_json(&path) { return info; }
    }
    let local = find_by_slug(project, "local_builds", slug);
    let queue = find_by_slug(project, "run_queue", slug);
    let registry = project.get("build_registry").and_then(|records| records.get(slug));
    let null = Value::Null;
    let fallback_source = crate::build_source_for(project, queue.unwrap_or(&null), slug);
    let fallback_source = fallback_source.trim();
    let source = first_text(&[
        local.map(|value| text(value, "source")),
        queue.map(|value| text(value, "source")),
        registry.map(|value| text(value, "source")),
        (!fallback_source.is_empty()).then_some(fallback_source),
    ]).to_string();
    let name = first_text(&[
        local.map(|value| text(value, "name")),
        queue.map(|value| text(value, "name")),
        registry.map(|value| text(value, "name")),
        (!build_name.is_empty()).then_some(build_name),
        (!slug.is_empty()).then_some(slug),
    ]).to_string();
    let name = if name.is_empty() { "unknown".to_string() } else { name };
    let display = if build_name.is_empty() { name.clone() } else { build_name.to_string() };
    let version = first_text(&[
        local.map(|value| text(value, "version")),
        queue.map(|value| text(value, "revision")),
        registry.map(|value| text(value, "revision")),
    ]).to_string();
    let version = if version.is_empty() && local.is_some() { "local".to_string() } else { version };
    let sha256 = first_text(&[
        local.map(|value| text(value, "sha256")),
        registry.map(|value| text(value, "sha256")),
    ]).to_string();
    let commit = first_text(&[
        local.map(|value| text(value, "commit")),
        queue.map(|value| text(value, "commit")),
        registry.map(|value| text(value, "commit")),
        (!sha256.is_empty()).then_some(sha256.as_str()),
    ]).to_string();
    let exe = first_text(&[
        local.map(|value| text(value, "exe")),
        queue.map(|value| text(value, "exe_path")),
        registry.map(|value| text(value, "exe")),
    ]).to_string();
    let run_exe = first_text(&[
        local.map(|value| text(value, "runExe")),
        queue.map(|value| text(value, "runExe")),
        registry.map(|value| text(value, "runExe")),
        (!exe.is_empty()).then(|| Path::new(&exe).file_name().and_then(|name| name.to_str()).unwrap_or("")),
    ]).to_string();
    let mut info = serde_json::Map::new();
    info.insert("name".to_string(), json!(name));
    info.insert("display".to_string(), json!(display));
    info.insert("source".to_string(), json!(source));
    info.insert("version".to_string(), json!(version));
    info.insert("commit".to_string(), json!(commit));
    info.insert("exe".to_string(), json!(exe));
    info.insert("runExe".to_string(), json!(run_exe));
    info.insert("ready".to_string(), json!(true));
    if let Some(local) = local {
        info.insert("local".to_string(), json!(true));
        let sha = text(local, "sha256");
        if !sha.is_empty() { info.insert("sha256".to_string(), json!(sha)); }
    }
    Value::Object(info)
}

/// The ZIP's name with the build's name of `build-info.json`, when that is another one than Meridian's own (`slug`).
/// Replaces a trailing 6-hex-char hash in the ZIP filename with the build's version/tag
/// when one is known in `build_info` (`version` or `ref`), e.g. `mothercore-v0.4.2-ss-freecam-...zip`.
fn named_like_its_release(target: PathBuf, slug: &str, build_info: &Value) -> PathBuf {
    let file = target.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let Some(rest) = file.strip_prefix(slug).filter(|r| r.starts_with('-') && !slug.is_empty()) else {
        return target;
    };
    let site = {
        let recorded = text(build_info, "site_id");
        if recorded.is_empty() { site_id_of(build_info, slug) } else { recorded.to_string() }
    };
    let version = first_text(&[
        build_info.get("version").and_then(Value::as_str),
        build_info.get("ref").and_then(Value::as_str),
    ]);
    let desired = upload_stem(&site, version);
    if !desired.is_empty() && desired != slug {
        target.with_file_name(format!("{desired}{rest}"))
    } else {
        target
    }
}

/// The game's output as `measured/<run>/victory.log`, where the upload bot looks for the graphics card. Its line
/// has the form of the logs that the bot knows. The card is the one the game itself names, else the PC's first real one.
fn log_for_bots(stdout: &str, pc_info: &Value) -> String {
    let named = stdout.lines().filter_map(|line| line.strip_prefix("gpu ")).find_map(|rest| rest.split_once(" (vendor")).map(|(card, _)| card.trim());
    let card = named.or_else(|| pc_info["gpus"][0]["name"].as_str().map(str::trim)).filter(|card| !card.is_empty());
    match card.filter(|_| !stdout.contains("adapter=") && !stdout.contains("adapter name=")) {
        Some(card) => format!("adapter={card} adapter_index=0\nThe line above was added by Meridian. The game's own output follows.\n{stdout}"),
        None => stdout.to_string(),
    }
}

/// The build's name in freecam.json of the ZIP. Upload bots take a commit at its end for the version, so the mark of
/// the program (six digits of its SHA-256) makes way for the release's commit, or for nothing when that is unknown.
/// A build that the user added by hand has no slug in `build_info`: `flown` is the one that its flight has.
fn slug_for_bots(build_info: &Value, flown: &str) -> String {
    let site = text(build_info, "site_id");
    let (slug, commit) = (text(build_info, "slug"), text(build_info, "commit"));
    let slug = if !site.is_empty() { site } else if slug.is_empty() { flown } else { slug };
    let hex = |word: &str| word.chars().all(|c| c.is_ascii_hexdigit());
    let name = slug.rsplit_once('-').filter(|(_, mark)| mark.len() == 6 && hex(mark)).map_or(slug, |(name, _)| name);
    if commit.len() == 40 && hex(commit) { format!("{name}-{}", &commit[..6]) } else { name.to_string() }
}

fn write_with(flight: &Path, metadata: &Metadata) -> Result<(PathBuf, Vec<String>), String> {
    let summary = read_json(&flight.join("freecam.json")).unwrap_or(Value::Null);
    let target = path_for(flight).map(|target| named_like_its_release(target, text(&summary, "slug"), &metadata.build_info))
        .ok_or_else(|| format!("Not a flight folder: {}", flight.display()))?;
    let failed = |err: io::Error| format!("Could not write {}: {}", target.display(), err);
    // Read once. The data points and the page asked for the same zones four times, each time from the files.
    let measured = flight.join("measured");
    let round = crate::quality::read_round(&measured);
    let quality = crate::quality::of_round(&measured, &round);
    let mut points = crate::flight_points::of(flight, &summary, &quality);
    if summary.is_object() { points.push(("REVIEW.txt".to_string(), crate::fidelity::review(&summary))); }
    if let Some(page) = crate::flight_report::page(&summary, &quality, &round.zones) { points.push(("report.html".to_string(), page)); }
    // freecam.json in the ZIP names the build as build-info.json does.
    let (name, display) = (slug_for_bots(&metadata.build_info, text(&summary, "slug")), text(&metadata.build_info, "display"));
    let renamed = (summary.is_object() && !name.is_empty() && name != text(&summary, "slug")).then(|| {
        let mut copy = summary.clone();
        copy["slug"] = json!(name);
        if !display.is_empty() { copy["build"] = json!(display); }
        serde_json::to_string_pretty(&copy).unwrap_or_default()
    });
    fs::create_dir_all(target.parent().unwrap_or(flight)).map_err(failed)?;
    // Under another name first, so a ZIP with the right name is always whole.
    let part = target.with_extension("zip.part");
    let mut unread = Vec::new();
    let written = (|| -> io::Result<()> {
        let mut zip = zip::ZipWriter::new(File::create(&part)?);
        let mut sums = Vec::new();
        let mut add = |name: &str, body: &[u8]| -> io::Result<()> {
            if name.contains([':', '\\']) || name.split('/').any(|c| matches!(c, "" | "." | "..")) {
                return Err(io::Error::other("Unsafe archive path"));
            }
            let csv;
            let body = if name.ends_with(".csv") {
                csv = private_csv(body)?;
                csv.as_slice()
            } else { body };
            sums.push((name.to_string(), crate::verify::sha256(body)));
            zip.start_file(name, SimpleFileOptions::default())?;
            zip.write_all(body)
        };
        for (name, value) in [("build-info.json", &metadata.build_info), ("pc-info.json", &metadata.pc_info)] {
            let body = serde_json::to_string_pretty(value)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            let body = crate::issue_report::clean_copy(&body);
            add(name, body.as_bytes())?;
        }
        if summary["complete"] != true || summary["status"] != "complete" || !crate::receipt::read_gate_receipt(&flight.join("gate_receipt.json"))
            .is_some_and(|receipt| receipt.overall == Some(crate::receipt::Verdict::Pass)) {
            add("DIAGNOSTIC-ONLY.txt", b"Not publishable: failed, incomplete or unverified flight.\n")?;
        }
        // A log of the game is in the ZIP twice: under the name of its first zone, as the kit has it, and where the
        // runner wrote it. Cleaning goes over all of a log many times, so the second copy takes the text of the first.
        let mut cleaned: Vec<(&str, String)> = Vec::new();
        for (name, body) in &points {
            if name.ends_with(".csv") { add(name, body.as_bytes())?; continue; }
            let clean = crate::issue_report::clean_copy(body);
            add(name, clean.as_bytes())?;
            if name.ends_with(".log") { cleaned.push((body.as_str(), clean)); }
        }
        let mut has_measured_victory_log = false;
        let mut measured_game_stdout: Option<String> = None;
        for file in files(flight, &mut unread) {
            let name = file.strip_prefix(flight).unwrap_or(&file).to_string_lossy().replace('\\', "/");
            if !allowed_file(&name) { continue; }
            if name.eq_ignore_ascii_case("build-info.json") || name.eq_ignore_ascii_case("pc-info.json") || points.iter().any(|(point, _)| name.eq_ignore_ascii_case(point)) {
                continue;
            }
            if name.starts_with("measured/") && name.ends_with("/victory.log") {
                has_measured_victory_log = true;
            }
            let body = match fs::read(&file) {
                Ok(_) if name == "freecam.json" && renamed.is_some() => renamed.clone().unwrap_or_default().into_bytes(),
                Ok(body) => body,
                Err(_) => { unread.push(name); continue; }
            };
            if has_extension(&file, &CLEANED) {
                let text = crate::issue_report::decode_text_bytes(&body);
                // The same text gives the same clean text, whichever file it is from. Each is taken once.
                let clean = match cleaned.iter().position(|(raw, _)| *raw == text.as_str()) {
                    Some(at) => cleaned.swap_remove(at).1,
                    None => crate::issue_report::clean_copy(&text),
                };
                add(&name, clean.as_bytes())?;
                if name == "measured/run/game-stdout.txt" { measured_game_stdout = Some(clean); }
            } else {
                add(&name, crate::issue_report::decode_text_bytes(&body).as_bytes())?;
            }
        }
        if let (false, Some(stdout)) = (has_measured_victory_log, &measured_game_stdout) {
            add("measured/run/victory.log", crate::issue_report::clean_copy(&log_for_bots(stdout, &metadata.pc_info)).as_bytes())?;
        }
        zip.start_file(crate::verify::SUMS, SimpleFileOptions::default())?;
        zip.write_all(crate::verify::sums(&sums).as_bytes())?;
        zip.finish()?.sync_all()?;
        fs::rename(&part, &target)
    })();
    if let Err(err) = written {
        let _ = fs::remove_file(&part);
        return Err(failed(err));
    }
    Ok((target, unread))
}

fn allowed_file(name: &str) -> bool {
    let parts: Vec<_> = name.split('/').collect();
    match parts.as_slice() {
        ["freecam.json" | "gate_receipt.json" | "background.json" | "out-of-memory.json"] => true,
        ["warmup" | "measured", "load.csv"] => true,
        // What the flight ran with.
        ["settings", id, "settings.ini"] => !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit()),
        ["warmup" | "measured", run, rest @ ..] if *run == "run" || (run.len() == 25 && run.starts_with("20")
            && run.bytes().all(|b| b.is_ascii_hexdigit() || matches!(b, b'T' | b'Z' | b'-'))) =>
            matches!(rest, ["result.json" | "report.txt" | "run.json" | "frames.csv" | "presents.csv" | "camera.log" | "victory.log"
                | "game-stdout.txt" | "game-stderr.txt" | "load.jsonl" | "background.jsonl"] | ["metrics", "virage.jsonl"]),
        _ => false,
    }
}

/// A table without what names the user: a program or a window in it can. A row that is cut short, as the last one of a
/// flight that was stopped can be, stays as it is.
fn private_csv(body: &[u8]) -> io::Result<Vec<u8>> {
    let decoded;
    let input = if crate::issue_report::is_utf16_bytes(body) {
        decoded = crate::issue_report::decode_text_bytes(body);
        decoded.as_bytes()
    } else {
        body
    };
    let mut reader = csv::ReaderBuilder::new().has_headers(false).flexible(true).from_reader(input);
    let mut writer = csv::WriterBuilder::new().flexible(true).from_writer(Vec::new());
    let mut private_columns = Vec::new();
    // The same few names stand in each of some hundred thousand rows.
    let mut known: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for (row, record) in reader.records().enumerate() {
        let record = record?;
        for (column, field) in record.iter().enumerate() {
            if row == 0 {
                let key = field.trim_start_matches('\u{feff}').to_ascii_lowercase().replace([' ', '_', '-'], "");
                if matches!(key.as_str(), "user" | "username" | "hostname" | "computername" | "home" | "wineprefix"
                    | "exepath" | "executablepath" | "commandline") {
                    private_columns.push(column);
                }
            }
            if row > 0 && private_columns.contains(&column) {
                writer.write_field("<private>")?;
            } else if field.parse::<f64>().is_ok() || matches!(field, "" | "NA") {
                writer.write_field(field)?;
            } else if let Some(clean) = known.get(field) {
                writer.write_field(clean)?;
            } else {
                let clean = crate::issue_report::clean_copy(field);
                writer.write_field(&clean)?;
                if known.len() < 10_000 { known.insert(field.to_string(), clean); }
            }
        }
        writer.write_record(None::<&[u8]>)?;
    }
    writer.into_inner().map_err(|err| err.into_error())
}

#[test]
fn private_csv_and_prefix_exclusion() {
    assert!(!allowed_file("measured/run/pfx/drive_c/victory.log"));
    assert!(!allowed_file("measured/run/private.txt"));
    assert!(allowed_file("warmup/load.csv"));
    assert!(allowed_file("measured/load.csv") && allowed_file("measured/run/report.txt"));
    assert!(allowed_file("settings/7952987A/settings.ini") && !allowed_file("settings/7952987A/storage/settings.ini"));
    assert_eq!(private_csv(b"User Name,hostname,time\njoe,pc,1.0\n").unwrap(), b"User Name,hostname,time\n<private>,<private>,1.0\n");
    let clean = private_csv(b"label,time\n\"/home/someone/file, test\",1.020\n").unwrap();
    assert_eq!(String::from_utf8(clean).unwrap(), "label,time\n\"/home/<user>/file, test\",1.020\n");
    assert_eq!(private_csv(b"app,ms,mode\r\ngame.exe,1.0,x\r\ngame.ex").unwrap(), b"app,ms,mode\ngame.exe,1.0,x\ngame.ex\n", "a row cut short");
}

#[test]
fn utf16_logs_and_csvs_are_decoded_and_scrubbed() {
    use std::io::Read as _;

    let encode_utf16 = |text: &str, be: bool, bom: bool| -> Vec<u8> {
        let mut out = Vec::new();
        if bom {
            out.extend_from_slice(if be { b"\xfe\xff" } else { b"\xff\xfe" });
        }
        for unit in text.encode_utf16() {
            out.extend_from_slice(&if be { unit.to_be_bytes() } else { unit.to_le_bytes() });
        }
        out
    };

    let csv_src = "User Name,path,ms\nbob,C:\\Users\\bob\\game.exe,1.5\n";
    let expected_csv = "User Name,path,ms\n<private>,C:\\Users\\<user>\\game.exe,1.5\n";
    for (be, bom) in [(false, true), (false, false), (true, true), (true, false)] {
        let raw = encode_utf16(csv_src, be, bom);
        let cleaned = private_csv(&raw).unwrap();
        assert_eq!(String::from_utf8(cleaned).unwrap(), expected_csv, "be={be} bom={bom}");
    }

    let dir = crate::build_repairs::ScratchFolder::new("flightziputf16").unwrap();
    let flight = dir.0.join("20261226T010203Z-demo-series-s");
    let run = flight.join("measured").join("run");
    fs::create_dir_all(&run).unwrap();
    fs::write(flight.join("freecam.json"), r#"{"status":"failed"}"#).unwrap();
    fs::write(run.join("victory.log"), encode_utf16("loading C:\\Users\\bob\\build\\x.dll\n", false, true)).unwrap();
    fs::write(run.join("game-stderr.txt"), encode_utf16("hostname=DESKTOP-XYZ\n", true, true)).unwrap();
    fs::write(run.join("presents.csv"), encode_utf16(csv_src, false, false)).unwrap();

    let metadata = Metadata { build_info: json!({"name": "demo"}), pc_info: json!({}) };
    let (zip, unread) = write_with(&flight, &metadata).unwrap();
    assert!(unread.is_empty(), "{unread:?}");
    let mut archive = zip::ZipArchive::new(File::open(&zip).unwrap()).unwrap();
    let mut read = |name: &str| {
        let mut text = String::new();
        archive.by_name(name).unwrap().read_to_string(&mut text).unwrap();
        text
    };
    assert_eq!(read("measured/run/victory.log"), "loading C:\\Users\\<user>\\build\\x.dll\n");
    assert_eq!(read("measured/run/game-stderr.txt"), "hostname=<user>\n");
    assert_eq!(read("measured/run/presents.csv"), expected_csv);
}

#[test]
fn load_csv_is_included_in_the_exported_zip() {
    use std::io::Read as _;
    let dir = crate::build_repairs::ScratchFolder::new("flightzipload").unwrap();
    let flight = dir.0.join("20261226T010203Z-demo-series-s");
    fs::create_dir_all(flight.join("measured")).unwrap();
    fs::write(flight.join("freecam.json"), r#"{"status":"complete","complete":true}"#).unwrap();
    let body = format!("{}\n1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16\n", crate::flight_load::HEADER);
    fs::write(flight.join("measured").join(crate::flight_load::FILE), &body).unwrap();
    let metadata = Metadata { build_info: json!({"name": "demo"}), pc_info: json!({}) };
    let (zip, _) = write_with(&flight, &metadata).unwrap();
    let mut archive = zip::ZipArchive::new(File::open(&zip).unwrap()).unwrap();
    let mut text = String::new();
    archive.by_name("measured/load.csv").unwrap().read_to_string(&mut text).unwrap();
    assert_eq!(text, body);
}

fn has_extension(file: &Path, list: &[&str]) -> bool {
    file.extension().is_some_and(|ext| list.iter().any(|known| ext.eq_ignore_ascii_case(known)))
}

/// The result files below `dir`, sorted. Links are not followed.
fn files(dir: &Path, unread: &mut Vec<String>) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        unread.push(dir.file_name().unwrap_or_default().to_string_lossy().into_owned());
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let (path, Ok(kind)) = (entry.path(), entry.file_type()) else { continue };
        if crate::safe_names::is_link(&path) { continue; }
        if kind.is_dir() {
            if !NOT_RESULTS.iter().any(|name| entry.file_name().eq_ignore_ascii_case(name)) { found.extend(files(&path, unread)); }
        } else if entry.file_name().eq_ignore_ascii_case(crate::background::NAMES_FILE) {
            // The names of the programs on this PC are nobody else's business.
        } else if kind.is_file() && (has_extension(&path, &CLEANED) || has_extension(&path, &TABLES)) {
            found.push(path);
        }
    }
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn test_metadata() -> Metadata {
        Metadata {
            build_info: json!({
                "name": "demo", "display": "Demo", "source": "https://example.invalid/demo",
                "version": "v1", "commit": "0123456789abcdef", "ready": true,
                "exe": "C:\\Users\\Jane Doe\\demo.exe"
            }),
            pc_info: json!({
                "cpu": "Test CPU", "cores": 8, "threads": 16,
                "gpus": [{"name": "Test GPU", "driver": "1.2.3"}]
            }),
        }
    }

    #[test]
    fn a_failed_flight_gets_a_zip_with_all_its_results() {
        let dir = crate::build_repairs::ScratchFolder::new("flightzip").unwrap();
        let flight = dir.0.join("20261222T174759Z-demo-series-s");
        let run = flight.join("warmup").join("20261222T174817Z-0b4a5fb0");
        for folder in [run.join("metrics"), run.join("data").join("7952987A")] { fs::create_dir_all(folder).unwrap(); }
        let put = |file: PathBuf, text: &str| fs::write(file, text).unwrap();
        put(flight.join("freecam.json"), r#"{"status":"failed"}"#);
        put(run.join("run.json"), r#"{"status":"failed","port":"C:\\Users\\Jane Doe\\port.exe"}"#);
        put(run.join("victory.log"), "loading C:\\Users\\Jane Doe\\build\\x.dll\n");
        put(run.join("presents.csv"), "Application,Home,ms\r\nx.exe,1,2\r\nC:\\Users\\Jane Doe\\x.exe,1,2\r\n");
        // The Windows folder of Proton and the raw logs of MangoHud, as a flight on Linux has them.
        for folder in ["proton/pfx/drive_c", "mangohud"] {
            fs::create_dir_all(run.join(folder)).unwrap();
            put(run.join(folder).join("private.csv"), "a\n");
            put(run.join(folder).join("private.log"), "a\n");
        }
        put(run.join("metrics").join("virage.jsonl"), "{\"metric\":\"x\"}\n");
        put(run.join("data").join("7952987A").join("settings.ini"), "game data");
        put(run.join("virage.dll"), "program");
        put(run.join("flight-hang.dmp"), "memory");

        let (zip, unread) = write_with(&flight, &test_metadata()).unwrap();
        assert_eq!(zip, dir.0.join("zips").join("demo-ss-freecam-20261222T174759Z.zip"));
        assert_eq!((Some(&zip), unread.len()), (path_for(&flight).as_ref(), 0));
        let mut archive = zip::ZipArchive::new(File::open(&zip).unwrap()).unwrap();
        let names: Vec<String> = archive.file_names().filter_map(|n| n.ok().map(|s| s.into_owned())).collect();
        let part = "warmup/20261222T174817Z-0b4a5fb0";
        for name in ["build-info.json".to_string(), "pc-info.json".to_string(), "freecam.json".to_string(),
            format!("{part}/run.json"), format!("{part}/victory.log"), format!("{part}/presents.csv"),
            format!("{part}/metrics/virage.jsonl")] {
            assert!(names.contains(&name), "{name} in {names:?}");
        }
        assert!(names.iter().any(|n| n == "DIAGNOSTIC-ONLY.txt"));
        assert_eq!(names.len(), 10, "{names:?}");
        let mut review = String::new();
        archive.by_name("REVIEW.txt").unwrap().read_to_string(&mut review).unwrap();
        assert!(review.starts_with("Notes for reviewers\n") && review.contains("Fidelity: not counted"), "{review}");
        for name in ["run.json", "victory.log"] {
            let mut text = String::new();
            archive.by_name(&format!("{part}/{name}")).unwrap().read_to_string(&mut text).unwrap();
            assert!(!text.contains("Jane") && text.contains("<user>"), "{text}");
            if name == "run.json" { serde_json::from_str::<serde_json::Value>(&text).unwrap(); }
        }
        let mut table = String::new();
        archive.by_name(&format!("{part}/presents.csv")).unwrap().read_to_string(&mut table).unwrap();
        assert_eq!(table, "Application,Home,ms\nx.exe,<private>,2\nC:\\Users\\<user>\\x.exe,<private>,2\n");
        let mut build_info = String::new();
        archive.by_name("build-info.json").unwrap().read_to_string(&mut build_info).unwrap();
        assert!(!build_info.contains("Jane") && build_info.contains("<user>"), "{build_info}");
        let parsed: Value = serde_json::from_str(&build_info).unwrap();
        assert_eq!(parsed["name"], json!("demo"));
        let mut pc_info = String::new();
        archive.by_name("pc-info.json").unwrap().read_to_string(&mut pc_info).unwrap();
        let parsed: Value = serde_json::from_str(&pc_info).unwrap();
        assert_eq!(parsed["cpu"], json!("Test CPU"));
        // A second time writes over the first one and leaves nothing behind.
        write_with(&flight, &test_metadata()).unwrap();
        assert_eq!(fs::read_dir(dir.0.join("zips")).unwrap().count(), 1);
    }

    /// The ZIP reads the measured round once and cleans each log of the game once. What it holds is what it held
    /// when the data points and the page each read the round for themselves, and each copy of a log was cleaned.
    #[test]
    fn a_flight_with_frames_has_its_logs_clean_in_both_places_and_its_page() {
        let dir = crate::build_repairs::ScratchFolder::new("flightziplogs").unwrap();
        let flight = dir.0.join("20261226T010203Z-demo-series-x");
        let run = flight.join("measured").join("run");
        fs::create_dir_all(&run).unwrap();
        let camera = "H 2 1000 20 1 10\nU 1 21 2 6 1\nP 0 5000\nP 4 10000\nP 5 12000\nP 6 12100\nZ RELEASED 0\n";
        let frames = (0..20).fold("Application,ProcessID,SwapChainAddress,MsBetweenPresents,CPUStartQPC\n".to_string(), |text, at| text + &format!("demo.exe,42,0xA,100,{}\n", 10_001 + at * 100));
        let (out, err) = ("gpu     A Card (vendor 0x10de), driver 1\nloading C:\\Users\\Jane Doe\\build\\x.dll\n", "shaders from C:\\Users\\Jane Doe\\cache\n");
        for (name, text) in [("camera.log", camera), ("frames.csv", frames.as_str()), ("game-stdout.txt", out), ("game-stderr.txt", err)] { fs::write(run.join(name), text).unwrap(); }
        fs::write(run.join("result.json"), json!({"schema": 1, "status": "ok", "zones": [{"name": "coast", "status": "ok", "reason": null, "seconds": 2.0, "capture": {"frames": 20, "low_1pct_fps": 10.0}}]}).to_string()).unwrap();
        let summary = json!({"build": "demo", "console": "series-x", "console_label": "Series X", "track": "city", "fps_cap": 240, "rules": "2026-12-24-uniform", "complete": true,
            "started_utc": "2026-12-26T01:02:03Z", "finished_utc": "2026-12-26T01:30:00Z", "measured": {"fps": 10.0, "track_sha256": "ab", "passes": [{"index": 1, "name": "coast", "fps": 10.0}]},
            "check": {"overall": "HOLD", "gates": {"G1": {"status": "PASS", "detail": ""}}, "parity": {"status": "HOLD", "detail": "no readback"}, "findings": []}});
        fs::write(flight.join("freecam.json"), summary.to_string()).unwrap();

        let (zip, unread) = write_with(&flight, &test_metadata()).unwrap();
        assert!(unread.is_empty(), "{unread:?}");
        let mut archive = zip::ZipArchive::new(File::open(&zip).unwrap()).unwrap();
        let mut read = |name: &str| {
            let mut text = String::new();
            archive.by_name(name).unwrap_or_else(|_| panic!("{name} is not in the ZIP")).read_to_string(&mut text).unwrap();
            text
        };
        let clean = crate::issue_report::clean_copy;
        assert!(!clean(out).contains("Jane") && clean(out).contains("<user>") && clean(out) != clean(err));
        for (point, file, raw) in [("coast.game.log", "measured/run/game-stdout.txt", out), ("coast.game.err.log", "measured/run/game-stderr.txt", err)] {
            assert_eq!((read(point), read(file)), (clean(raw), clean(raw)), "{point}");
        }
        assert_eq!(read("measured/run/victory.log"), log_for_bots(&clean(out), &test_metadata().pc_info));
        let measured = flight.join("measured");
        let points = crate::flight_points::of(&flight, &summary, &crate::quality::of(&measured));
        let summary_of_run = &points.iter().find(|(name, _)| name == "run_summary.json").unwrap().1;
        assert_eq!(read("run_summary.json"), clean(summary_of_run));
        let page = crate::flight_report::page(&summary, &crate::quality::of(&measured), &crate::quality::zones(camera, &frames)).unwrap();
        assert_eq!(read("report.html"), clean(&page));
    }

    #[test]
    fn a_build_added_as_a_program_is_named_by_its_build_txt() {
        let dir = crate::build_repairs::ScratchFolder::new("flightrelease").unwrap();
        let bin = dir.0.join("Larp").join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(dir.0.join("build-info")).unwrap();
        fs::write(bin.join("larp.exe"), "MZ program").unwrap();
        let project = json!({"build_dir": dir.0.to_string_lossy(), "local_builds": [{"slug": "larp-1a2b3c", "name": "larp", "exe": bin.join("larp.exe").to_string_lossy(), "version": "local"}]});
        fs::write(dir.0.join("build-info/larp-1a2b3c.json"), r#"{"name":"larp-1a2b3c","display":"larp","commit":"local"}"#).unwrap();
        let info = || build_info_for(&project, "larp-1a2b3c", "larp", None);
        assert_eq!((&info()["display"], info().get("source")), (&json!("larp"), None));

        let note = |sha: &str| fs::write(dir.0.join("Larp/BUILD.txt"), format!("LarpRTX - Windows\nNot official: https://github.com/someone/larp-rtx (a fork).\nTag: v0.4.2\nCommit: c5d6ac5563a8796e2e99729f030262d3ca98a40c\nlarp.exe SHA-256: {sha}\n")).unwrap();
        note(&"AB".repeat(32));
        assert_eq!(info().get("source"), None, "a BUILD.txt of another program");
        let sha = crate::sha256_file(&bin.join("larp.exe"));
        note(&sha.to_uppercase());
        for (key, value) in [("name", "larp-rtx-1a2b3c"), ("slug", "larp-rtx-1a2b3c"), ("display", "larp-rtx"), ("source", "https://github.com/someone/larp-rtx"), ("version", "v0.4.2"), ("commit", "c5d6ac5563a8796e2e99729f030262d3ca98a40c"), ("sha256", sha.as_str())] {
            assert_eq!(info()[key], json!(value), "{key}");
        }
        let newer = "cd".repeat(32);
        assert_eq!(build_info_for(&project, "larp-1a2b3c", "larp", Some(&newer)).get("source"), None, "another program flew");

        let flight = dir.0.join("20261225T195847Z-larp-1a2b3c-series-s");
        fs::create_dir_all(&flight).unwrap();
        fs::write(flight.join("freecam.json"), r#"{"slug":"larp-1a2b3c","build":"larp","status":"complete"}"#).unwrap();
        assert_eq!(path_for(&flight).unwrap().file_name().unwrap(), "larp-1a2b3c-ss-freecam-20261225T195847Z.zip");
        for _ in 0..2 {
            let (zip, _) = write(&flight, &project).unwrap();
            assert_eq!(zip.file_name().unwrap(), "larp-rtx-v0.4.2-ss-freecam-20261225T195847Z.zip");
            assert_eq!(path_for(&flight).unwrap(), zip);
            let mut text = String::new();
            zip::ZipArchive::new(File::open(&zip).unwrap()).unwrap().by_name("freecam.json").unwrap().read_to_string(&mut text).unwrap();
            let named: Value = serde_json::from_str(&text).unwrap();
            assert_eq!((&named["slug"], &named["build"], &named["status"]), (&json!("larp-rtx-c5d6ac"), &json!("larp-rtx"), &json!("complete")));
        }
    }

    #[test]
    fn the_log_names_the_graphics_card_for_the_upload_bot() {
        let pc = json!({"gpus": [{"name": "Other GPU"}]});
        assert!(log_for_bots("os  Windows\ngpu     NVIDIA GeForce RTX 5070 (vendor 0x10de), driver 1\n", &pc).starts_with("adapter=NVIDIA GeForce RTX 5070 adapter_index=0\n"));
        assert!(log_for_bots("nothing\n", &pc).starts_with("adapter=Other GPU adapter_index=0\n"));
        assert_eq!(log_for_bots("nothing\n", &json!({})), "nothing\n");
        assert_eq!(log_for_bots("adapter name=A luid=1\n", &pc), "adapter name=A luid=1\n");
        assert_eq!(slug_for_bots(&json!({"slug": "revive-1372d7", "commit": "local"}), "other-123456"), "revive");
        assert_eq!(slug_for_bots(&json!({"slug": "clancy-larp", "commit": ""}), ""), "clancy-larp");
        let by_hand = json!({"name": "ReVIve", "commit": "4283796460331425ed7b4b6444fb616d304b6090"});
        assert_eq!(slug_for_bots(&by_hand, "revive-503430"), "revive-428379");
        assert_eq!(slug_for_bots(&json!({}), "revive-503430"), "revive");
        assert_eq!(slug_for_bots(&json!({"site_id": "tequila", "slug": "recompdev--tequila-4b5f03", "commit": ""}), ""), "tequila");
    }

    #[test]
    fn upload_names_use_the_activity_site_id_and_a_clean_version() {
        assert_eq!(clean_version("refs/tags/v0.8.1"), "v0.8.1");
        assert_eq!(clean_version("refs-tags-v0.8.1"), "v0.8.1");
        let tequila = json!({"name": "recompdev--tequila-4b5f03", "display": "recompdev--tequila", "source": "https://git.gtahub.st/github/recompdev--tequila.git", "version": "refs/tags/v0.8.1"});
        let rafx = json!({"name": "rafx-nvidia-41e7af", "display": "Rafx-Nvidia", "source": "https://github.com/FaelSemW/Rafx-Nvidia", "version": "v1.2.6"});
        let vodka = json!({"name": "vodka-continued-b6c869", "display": "vodka-continued", "source": "https://git.gtahub.st/ClemEsBot1/vodka-continued", "version": "vodka-continued-1.1.4"});
        assert_eq!(site_id_of(&tequila, "recompdev--tequila-4b5f03"), "tequila");
        assert_eq!(site_id_of(&rafx, "rafx-nvidia-41e7af"), "rafx");
        assert_eq!(site_id_of(&vodka, "vodka-continued-b6c869"), "vodka-continued");
        assert_eq!(upload_stem("tequila", "refs/tags/v0.8.1"), "tequila-v0.8.1");
        assert_eq!(upload_stem("rafx", "v1.2.6"), "rafx-v1.2.6");
        assert_eq!(upload_stem("vodka-continued", "vodka-continued-1.1.4"), "vodka-continued-1.1.4");
        assert_eq!(site_id_of(&json!({"name": "mine", "source": ""}), "mine-ababab"), "mine");
    }

    #[test]
    fn a_zip_is_named_like_the_kits_and_an_older_one_is_still_found() {
        assert_eq!(zip_name("20261225T195847Z-larp-6a9850-series-s").unwrap(), "larp-6a9850-ss-freecam-20261225T195847Z");
        assert_eq!(zip_name("20261225T195847Z-larp-6a9850-series-x").unwrap(), "larp-6a9850-sx-freecam-20261225T195847Z");
        assert_eq!((zip_name("20261225T195847Z-larp-6a9850"), zip_name("20261225T195847Z-series-s")), (None, None));
        let dir = crate::build_repairs::ScratchFolder::new("flightname").unwrap();
        let flight = dir.0.join("20261225T195847Z-larp-series-x");
        fs::create_dir_all(dir.0.join("zips")).unwrap();
        assert_eq!(path_for(&flight).unwrap().file_name().unwrap(), "larp-sx-freecam-20261225T195847Z.zip");
        let older = dir.0.join("zips").join("20261225T195847Z-larp-series-x.zip");
        fs::write(&older, "PK").unwrap();
        assert_eq!(path_for(&flight).unwrap(), older);
    }

    #[test]
    fn build_info_comes_from_work_then_local_build_record() {
        let dir = crate::build_repairs::ScratchFolder::new("flightmeta").unwrap();
        fs::create_dir_all(dir.0.join("build-info")).unwrap();
        let project = json!({
            "build_dir": dir.0.to_string_lossy(),
            "local_builds": [{
                "exe": "C:\\builds\\mothercore-run\\mothercore.exe",
                "name": "mothercore",
                "sha256": "753bc6eceda821d259360e9b75a618af3f36b62e7f5d211ab47383bc61fb2d26",
                "slug": "mothercore-753bc6",
                "version": "local"
            }]
        });
        fs::write(dir.0.join("build-info").join("dagorhir.json"),
            r#"{"name":"dagorhir","display":"Dagorhir","version":"v0.4.1","commit":"0c936088","ready":true}"#).unwrap();
        assert_eq!(build_info_for(&project, "dagorhir", "Dagorhir", Some(&"cd".repeat(32)))["display"], json!("Dagorhir"));
        assert_eq!(build_info_for(&project, "dagorhir", "Dagorhir", None)["version"], json!("v0.4.1"));

        let local = build_info_for(&project, "mothercore-753bc6", "mothercore", None);
        assert_eq!(local["name"], json!("mothercore"));
        assert_eq!(local["display"], json!("mothercore"));
        assert_eq!(local["version"], json!("local"));
        assert_eq!(local["site_id"], json!("mothercore"));
        assert_eq!(local["slug"], json!("mothercore-753bc6"));
        assert_eq!(local["commit"], json!("753bc6eceda821d259360e9b75a618af3f36b62e7f5d211ab47383bc61fb2d26"));
        assert_eq!(local["sha256"], json!("753bc6eceda821d259360e9b75a618af3f36b62e7f5d211ab47383bc61fb2d26"));
        assert_eq!(local["runExe"], json!("mothercore.exe"));
        assert_eq!(local["local"], json!(true));
        assert_eq!(local["ready"], json!(true));
    }

    #[test]
    fn a_program_built_anew_in_its_place_is_named_by_what_flew() {
        let dir = crate::build_repairs::ScratchFolder::new("flightrebuilt").unwrap();
        let (added, flown) = ("ab".repeat(32), "cd".repeat(32));
        let project = json!({"build_dir": dir.0, "local_builds": [
            {"slug": "mine-ababab", "name": "mine", "exe": dir.0.join("mine.exe"), "version": "local", "sha256": added}]});
        let flight = dir.0.join("20261229T005011Z-mine-ababab-series-s");
        let run = flight.join("measured/run");
        fs::create_dir_all(&run).unwrap();
        fs::write(flight.join("freecam.json"), r#"{"slug":"mine-ababab","build":"mine","status":"complete"}"#).unwrap();
        let ids = |info: &Value| [text(info, "sha256").to_string(), text(info, "commit").to_string()];
        let zipped = || {
            let (zip, _) = write(&flight, &project).unwrap();
            let mut raw = String::new();
            zip::ZipArchive::new(File::open(zip).unwrap()).unwrap().by_name("build-info.json").unwrap().read_to_string(&mut raw).unwrap();
            ids(&serde_json::from_str(&raw).unwrap())
        };
        // A flight that failed before the runner looked at the program.
        assert_eq!(zipped(), [added.clone(), added.clone()]);
        fs::write(run.join("result.json"), json!({"schema": 1, "status": "ok", "build": {"sha256": flown}}).to_string()).unwrap();
        assert_eq!(zipped(), [flown.clone(), flown.clone()]);
    }
}
