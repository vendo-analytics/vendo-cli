//! Asking for a value a command is missing (VE-3881, decided by Yalcin 2026-10-07, CLI 1.1).
//!
//! Where the group menu opens ([`output::can_show_menu`]: stdin, stdout and stderr terminals,
//! prompts not off, `TERM` not `dumb`), a command typed without a value it requires asks for it
//! instead of stopping with clap's usage error. A value with choices opens an arrow-key list with
//! type-to-filter ([`output::choose_value`]), loaded as its list command lists it (the account's apps,
//! sources, destinations, jobs, models and metrics, the methodologies, the platforms ready to connect,
//! a subject type's dictionary entries), or the values the API takes ([`DATA_TYPES`],
//! the dictionary's subject types); free text, a date and a file's path are a one-line question
//! ([`output::ask_text`]). Optional values are not asked. The values go into the
//! words where they would have been typed and [`crate::cli::parse`] parses them again, so the
//! command runs exactly as if they had been typed: global options, the y/N of a delete (VE-3823) and
//! `--json` as usual, and an ID goes in whole, so no short-ID lookup follows (VE-3831). Esc, Ctrl-C
//! and Ctrl-D leave quietly, running nothing.
//!
//! Without a terminal or with prompts off nothing here runs, and nothing is read or sent: the usage
//! error stays, byte for byte (`tests/snapshots/usage/`). A value [`VALUES`] does not name keeps
//! it at a terminal too.
//!
//! `--profile` typed with no name, and `vendo profile switch` with none, open the saved profiles in
//! the same list, under the same rule ([`choose_profile`]; VE-3892, decided by Yalcin 2026-10-07).

// `ApiError` carries request IDs and error details for the one error a
// command reports; its size doesn't matter on that path.
#![allow(clippy::result_large_err)]

use std::ffi::OsString;

use serde_json::Value;

use crate::{
    client::{ApiError, Client, payload},
    commands::{apps::role_label, catalog},
    config::ProfileSummary,
    context::Ctx,
    dictionary::{self, SUBJECT_TYPES},
    jobs::Job,
    js_text::cell,
    output::{self, ValueRow, js_truthy, short_id, time_ago},
    profile_display::shown_host,
    short_ids::{self, Listing, name_of},
    web_app,
};

/// How a missing value is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ask {
    /// One of the account's apps, sources, destinations, jobs, models or metrics, listed as its list
    /// command lists them (newest first); its full ID.
    Listed(Listed),
    /// A platform ready to connect, listed as `vendo catalog list` lists them by default (VE-3829):
    /// for `apps create --type` and `catalog get`; its app type.
    Platform,
    /// The type of the app given with the named value (`--app`, chosen just before it or typed), the
    /// one sync type the API takes for that app (vendo-web-v2 `lib/vendo/sources/lifecycle.ts`,
    /// `createSource`: "Sync type does not match app configuration"), in a list of that one row
    /// (Q3's default, open for Yalcin).
    TypeOfApp(&'static str),
    /// One of the data types the API takes for a destination ([`DATA_TYPES`]).
    DataType,
    /// A dictionary entry: its subject type first, from the ones the server accepts
    /// ([`SUBJECT_TYPES`], event first as `vendo dictionary list` lists events by default), then one
    /// of that type's entries as `vendo dictionary list --type <type>` lists them (Q11's default, open
    /// for Yalcin); its subject ID.
    DictionaryEntry,
    /// A one-line question; what is typed. A date (`rules preview --from`, `--to`) is not checked: the
    /// API decides, as when typed (Q12's default, open for Yalcin).
    Text,
    /// A file's path (`--config-file`, `--definition`) as a one-line question: relative to the current
    /// directory, with a leading `~/` (or `~` alone) read as HOME, as a shell would have expanded it
    /// (decision sheet #65, VE-4126). The answered line shows it as typed.
    Path,
}

/// The lists a value is chosen from by its ID: the account's, and the methodologies (the system's
/// too).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Listed {
    Apps,
    Sources,
    /// The API's integrations, which customers call destinations (VE-3828).
    Destinations,
    Jobs,
    Models,
    /// The web app's metrics route (`/api/metrics`, the key's; no account needed), which leaves the
    /// archived ones out as `vendo metrics list` does.
    Metrics,
    /// The web app's methodologies route (`/api/measurement/methodologies`, the key's), the system's
    /// and the account's as `vendo measurement methodologies list` lists them, in one response.
    Methodologies,
}

impl Listed {
    /// The rows of the list in its route's order, and whether there were more than it read: the
    /// pages of a short-ID lookup ([`listed_rows`]), or the methodologies' one response.
    async fn rows(self, client: &Client) -> Result<(Vec<Value>, bool), ApiError> {
        let listing = match self {
            Listed::Apps => Listing::Apps,
            Listed::Sources => Listing::Sources,
            Listed::Destinations => Listing::Destinations,
            Listed::Jobs => Listing::Jobs,
            Listed::Models => Listing::Models,
            Listed::Metrics => Listing::Metrics,
            Listed::Methodologies => {
                let res = web_app::methodologies(client, Vec::new()).await?;
                let rows = res.pointer("/data/methodologies").and_then(Value::as_array).cloned();
                return Ok((rows.unwrap_or_default(), false));
            }
        };
        listed_rows("id", |offset| short_ids::list_page(client, listing, None, offset)).await
    }

    /// The command that creates one, for the line an empty list ends with ([`nothing_to_choose`]).
    fn create(self) -> Option<&'static str> {
        match self {
            Listed::Apps => Some("vendo apps create"),
            Listed::Sources => Some("vendo sources create"),
            Listed::Destinations => Some("vendo destinations create"),
            Listed::Metrics => Some("vendo metrics create"),
            Listed::Jobs | Listed::Models | Listed::Methodologies => None,
        }
    }

    /// What the list command calls them, in its spinner (`Fetching sources...`) and in
    /// `No sources to choose from.`
    fn plural(self) -> &'static str {
        match self {
            Listed::Apps => "apps",
            Listed::Sources => "sources",
            Listed::Destinations => "destinations",
            Listed::Jobs => "jobs",
            Listed::Models => "models",
            Listed::Metrics => "metrics",
            Listed::Methodologies => "methodologies",
        }
    }

    /// A row of the list, as plain text: the short ID and the columns the list command's table
    /// shows to tell one from another, read as the table reads them (apps: name, type, role and
    /// state; sources: name, type and status; destinations: the two apps, `—` for a missing one as
    /// the table shows it, the data type and status; jobs: type, platform, status and when it
    /// started, `—` for no platform or no time; models: name, type and valid `yes`/`no`; metrics:
    /// name, format and status; methodologies: name, `system` or `account`, and click-path model).
    fn cells(self, row: &Value) -> Vec<String> {
        let text = |key: &str| Job(row).text(key).unwrap_or_default();
        let id = short_id(&text("id"));
        match self {
            Listed::Apps => vec![id, text("displayName"), text("appType"), role_label(row), text("state")],
            Listed::Sources => {
                let name = Job(row).text("appName").unwrap_or_else(|| "—".into());
                vec![id, name, text("syncType"), text("integrationStatus")]
            }
            Listed::Destinations => vec![id, apps_of(row), text("dataType"), text("status")],
            Listed::Jobs => {
                let job = Job(row);
                let platform = job.text("connectorType").unwrap_or_else(|| "—".into());
                // `time_ago`, which dims the dash it gives for no time: plain here.
                let started = job.started_or_created().filter(|at| !at.is_empty());
                let started = started.map_or_else(|| "—".into(), |at| time_ago(Some(&at)));
                vec![id, text("jobType"), platform, text("status"), started]
            }
            Listed::Models => {
                let valid = if row.get("isValid").is_some_and(js_truthy) { "yes" } else { "no" };
                vec![id, cell(row.get("name")), cell(row.get("modelType")), valid.into()]
            }
            Listed::Metrics => vec![id, cell(row.get("name")), cell(row.get("format")), cell(row.get("status"))],
            Listed::Methodologies => {
                let scope = if row.get("is_system").is_some_and(js_truthy) { "system" } else { "account" };
                vec![id, cell(row.get("name")), scope.into(), cell(row.get("click_path_model"))]
            }
        }
    }

    /// What the answered line names a chosen row by after its short ID, as its table names it:
    /// `(Menu Shop)`, `(Demo Shop → Demo Warehouse)`; a job, which has no name, by its type and platform. A
    /// selectable list's answered line names an item by it too (VE-3894, `crate::browse`).
    pub(crate) fn name(self, row: &Value) -> String {
        let text = |key: &str| Job(row).text(key).unwrap_or_default();
        match self {
            Listed::Apps => text("displayName"),
            Listed::Sources => text("appName"),
            Listed::Destinations => {
                let named = ["sourceAppName", "destinationAppName"].iter().any(|key| !text(key).is_empty());
                if named { apps_of(row) } else { String::new() }
            }
            // A job has no name: its type and platform (`export, bigquery`; decision sheet #69, VE-4126).
            Listed::Jobs => ["jobType", "connectorType"]
                .iter()
                .filter_map(|key| Job(row).text(key).filter(|text| !text.is_empty()))
                .collect::<Vec<_>>()
                .join(", "),
            Listed::Models | Listed::Metrics | Listed::Methodologies => name_of(row),
        }
    }
}

/// The widest a row's name may be in a pick list (decision sheet #74, VE-4126): a longer one ends in `…`,
/// so a row stays on one line of 80 columns. The answered line still names the item whole.
const NAME_COLUMNS: usize = 32;

/// `cells` with its name, the second cell, cut to `NAME_COLUMNS` as the terminal counts them.
fn fitted_name(mut cells: Vec<String>) -> Vec<String> {
    if let Some(name) = cells.get_mut(1) {
        *name = shortened(name, NAME_COLUMNS);
    }
    cells
}

/// `text` cut to at most `columns` display columns, ending in `…` when cut.
fn shortened(text: &str, columns: usize) -> String {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    if text.width() <= columns {
        return text.to_string();
    }
    let mut kept = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let width = ch.width().unwrap_or(0);
        if used + width + 1 > columns {
            break;
        }
        kept.push(ch);
        used += width;
    }
    kept.push('…');
    kept
}

/// A destination's two apps as `destinations get` titles them: `Demo Shop → Demo Warehouse`, `—`
/// for a missing one.
fn apps_of(row: &Value) -> String {
    let name = |key: &str| Job(row).text(key).filter(|name| !name.is_empty()).unwrap_or_else(|| "—".into());
    format!("{} → {}", name("sourceAppName"), name("destinationAppName"))
}

/// The data types `destinations create --data-type` lists: the current ones vendo-web-v2's
/// `DataTypeSchema` (`apps/web/lib/vendo/data-model.ts`) takes, `DATA_MODEL_ENTITIES` then
/// `DESTINATION_OUTPUT_TYPES` with `ad_data` once, leaving out the deprecated legacy `DATA_TYPES`
/// (decision sheet #64, VE-4126). A legacy one typed still goes to the API, which decides.
const DATA_TYPES: [&str; 6] = ["event", "ad_data", "user", "group", "audiences", "conversions"];

/// Every required value a command asks for: the command as the tree names it, the value's clap ID,
/// and how it is asked for. A value not here keeps the usage error.
const VALUES: [(&str, &str, Ask); 41] = [
    ("apps get", "id", Ask::Listed(Listed::Apps)),
    ("apps pause", "id", Ask::Listed(Listed::Apps)),
    ("apps resume", "id", Ask::Listed(Listed::Apps)),
    ("apps delete", "id", Ask::Listed(Listed::Apps)),
    ("apps update", "id", Ask::Listed(Listed::Apps)),
    ("apps create", "app_type", Ask::Platform),
    ("apps create", "name", Ask::Text),
    ("sources get", "id", Ask::Listed(Listed::Sources)),
    ("sources sync", "id", Ask::Listed(Listed::Sources)),
    ("sources pause", "id", Ask::Listed(Listed::Sources)),
    ("sources resume", "id", Ask::Listed(Listed::Sources)),
    ("sources delete", "id", Ask::Listed(Listed::Sources)),
    ("sources update", "id", Ask::Listed(Listed::Sources)),
    ("sources create", "app", Ask::Listed(Listed::Apps)),
    ("sources create", "sync_type", Ask::TypeOfApp("app")),
    ("destinations get", "id", Ask::Listed(Listed::Destinations)),
    ("destinations sync", "id", Ask::Listed(Listed::Destinations)),
    ("destinations refresh-source", "id", Ask::Listed(Listed::Destinations)),
    ("destinations pause", "id", Ask::Listed(Listed::Destinations)),
    ("destinations resume", "id", Ask::Listed(Listed::Destinations)),
    ("destinations delete", "id", Ask::Listed(Listed::Destinations)),
    ("destinations update", "id", Ask::Listed(Listed::Destinations)),
    ("destinations create", "dest_app", Ask::Listed(Listed::Apps)),
    ("destinations create", "data_type", Ask::DataType),
    ("destinations create", "config_file", Ask::Path),
    ("jobs get", "job_id", Ask::Listed(Listed::Jobs)),
    ("jobs cancel", "job_id", Ask::Listed(Listed::Jobs)),
    ("models get", "id", Ask::Listed(Listed::Models)),
    ("metrics get", "id", Ask::Listed(Listed::Metrics)),
    ("metrics update", "id", Ask::Listed(Listed::Metrics)),
    ("metrics activate", "id", Ask::Listed(Listed::Metrics)),
    ("metrics delete", "id", Ask::Listed(Listed::Metrics)),
    ("metrics create", "name", Ask::Text),
    ("metrics create", "definition", Ask::Path),
    ("catalog get", "app_type", Ask::Platform),
    // Hidden (VE-3827); asked for as `catalog get` asks (Q10's default, open for Yalcin).
    ("catalog credential-schema", "app_type", Ask::Platform),
    ("dictionary search", "query", Ask::Text),
    ("dictionary get", "subject_id", Ask::DictionaryEntry),
    ("measurement methodologies get", "id", Ask::Listed(Listed::Methodologies)),
    ("measurement rules preview", "from", Ask::Text),
    ("measurement rules preview", "to", Ask::Text),
];

fn asked_by(command: &str, value: &str) -> Option<Ask> {
    VALUES.iter().find(|(c, v, _)| *c == command && *v == value).map(|(_, _, ask)| *ask)
}

/// For a command whose words (`typed`, after [`crate::cli`]'s rewrites of hidden paths) leave out
/// values it requires, at a terminal where the group menu opens: asks for each, in clap's order, and
/// returns `args` (the words as given) with them where they would have been typed. `None` keeps the
/// usage error: another error, no terminal to ask at, a value [`VALUES`] does not name (all three
/// known before anything is read, sent or printed), nothing to choose from, or a prompt that cannot
/// run. With no API key, no account for a command that needs one ([`needs_account`]), a list that
/// cannot be read, or a typed app whose type cannot be read, the CLI ends with the error the command
/// would give (exit 1, the JSON error with `--json`), before anything more is asked.
pub async fn missing_values(
    root: &clap::Command,
    args: &[OsString],
    typed: &[OsString],
    err: &clap::Error,
    json: bool,
    from_menu: bool,
) -> Option<Vec<OsString>> {
    if err.kind() != clap::error::ErrorKind::MissingRequiredArgument || !output::can_show_menu() {
        return None;
    }
    let LeftOut { command: run, path, args: left_out, given, profile, debug } = left_out(root, typed)?;
    let command = path[1..].join(" ");
    let wanted: Vec<(&clap::Arg, Ask)> = left_out
        .into_iter()
        .map(|arg| Some((arg, asked_by(&command, arg.get_id().as_str())?)))
        .collect::<Option<_>>()?;
    if let Some(nothing) = nothing_to_update(&command, run, &given) {
        fail(&anyhow::anyhow!(nothing), json);
    }
    let ctx = Ctx::new(profile, debug);
    let client = ready(&ctx, &command).unwrap_or_else(|err| fail(&err, json));
    if from_menu {
        // The group menu's answered line (`? vendo apps get`) gives way to the first list or
        // question, which shows the same title (decision sheet #72, VE-4126).
        output::take_back_answer();
    }
    let mut answers = Vec::new();
    // Values filled in beside an answer: `apps create`'s role for a platform that can't be a source.
    let mut extra: Vec<(&clap::Arg, String)> = Vec::new();
    // The rows chosen from a list so far, by the value's clap ID: the app whose type goes with it.
    let mut chosen: Vec<(&str, Value)> = Vec::new();
    for (arg, ask) in wanted {
        // `vendo apps get`, `vendo apps create --type`: the command so far.
        let title = match arg.get_long() {
            Some(long) => format!("{} --{long}", path.join(" ")),
            None => path.join(" "),
        };
        // A question for a value with no flag says what to type, as a placeholder the answer
        // replaces (decision sheet #73, VE-4126): `search text` after `? vendo dictionary search`.
        let placeholder = arg.get_long().is_none().then(|| text_label(arg));
        let answer = match ask {
            Ask::Listed(listed) => {
                let only = narrowed(&command, arg.get_id().as_str());
                let row = choose_listed(&client, listed, only, &title, json).await?;
                let id = Job(&row).id();
                chosen.push((arg.get_id().as_str(), row));
                Some(id)
            }
            // `catalog get` describes any platform, those on request too; `apps create` connects
            // only the ready ones (decision sheet #67, VE-4126).
            Ask::Platform => {
                let platform = choose_platform(&client, &title, command.starts_with("catalog "), json).await?;
                if command == "apps create"
                    && let Some(role) = own_role(&platform, &given)
                {
                    let arg = run.get_arguments().find(|arg| arg.get_id() == "role")?;
                    let title = format!("{} --role", path.join(" "));
                    output::show_answered(&title, &format!("{role} · the platform can't be a source"));
                    extra.push((arg, role));
                }
                Some(Job(&platform).text("appType").unwrap_or_default())
            }
            Ask::TypeOfApp(app) => {
                let app = match chosen.iter().find(|(id, _)| *id == app) {
                    Some((_, row)) => row.clone(),
                    None => typed_app(&client, given.try_get_one::<String>(app).ok().flatten()?, json).await,
                };
                // The one type the API takes, filled in and said (decision sheet #63, VE-4126); an
                // app with none is the empty list's error.
                match Job(&app).text("appType").filter(|t| !t.is_empty()) {
                    Some(app_type) => {
                        output::show_answered(&title, &format!("{app_type} · the app's type"));
                        Some(app_type)
                    }
                    None => nothing_to_choose("sync types", None, json),
                }
            }
            Ask::DataType => {
                let at = choose(&title, "data types", &DATA_TYPES, None, |t| vec![t.to_string()], |t| t.to_string())?;
                Some(DATA_TYPES[at].to_string())
            }
            Ask::DictionaryEntry => choose_dictionary_entry(&client, &title, json).await,
            Ask::Text => output::ask_text(&title, placeholder.as_deref()),
            Ask::Path => output::ask_text(&title, placeholder.as_deref()).map(|path| expand_home(&path, &ctx.home)),
        };
        answers.push((arg, answer?));
        answers.append(&mut extra);
    }
    let filled = with_values(args, &answers);
    // The command the answers make, dimmed, so the flags can be typed next time (decision sheet #53,
    // VE-4126): `vendo apps create --type=google_ads --name=Ads`.
    eprintln!("{}", output::dim_err(&typed_line(&filled)));
    Some(filled)
}

/// `args` as a shell line after `vendo`, each word that a shell would split or expand quoted:
/// `vendo apps create --type=google_ads '--name=Ads Prod'`.
fn typed_line(args: &[OsString]) -> String {
    let quoted = |word: &OsString| {
        let word = word.to_string_lossy();
        let plain = !word.is_empty()
            && word.chars().all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c) || !c.is_ascii());
        if plain { word.into_owned() } else { format!("'{}'", word.replace('\'', "'\\''")) }
    };
    std::iter::once("vendo".to_string()).chain(args.iter().skip(1).map(quoted)).collect::<Vec<_>>().join(" ")
}

/// What a question for a value with no flag asks for: `search text` for `dictionary search`'s query,
/// else the value's name in its help (`<query>` read as `query`).
fn text_label(arg: &clap::Arg) -> String {
    match arg.get_id().as_str() {
        "query" => "search text".into(),
        id => arg.get_value_names().and_then(|names| names.first()).map_or(id.into(), |name| name.to_string()),
    }
}

/// For a required option typed with no value after it (`vendo apps create --type`, clap's "a value is
/// required" error), where the lists and questions open: `args` without that word, so that
/// [`crate::cli::parse`] parses them again and asks for the value as when the option is left out
/// (decision sheet #61, VE-4126). Only when that parse then misses a required value: an optional
/// option typed bare (`models list --type`) keeps clap's error.
pub fn without_bare_option(root: &clap::Command, args: &[OsString], err: &clap::Error) -> Option<Vec<OsString>> {
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    if err.kind() != ErrorKind::InvalidValue || !output::can_show_menu() {
        return None;
    }
    let empty = matches!(err.get(ContextKind::InvalidValue), Some(ContextValue::String(value)) if value.is_empty());
    let Some(ContextValue::String(option)) = err.get(ContextKind::InvalidArg) else { return None };
    let long = option.split_whitespace().next().filter(|word| word.starts_with("--"))?;
    if !empty {
        return None;
    }
    let at = args.iter().rposition(|arg| arg == long || arg == &OsString::from(format!("{long}=")))?;
    let mut without = args.to_vec();
    without.remove(at);
    let typed = crate::cli::rewrite_hidden_paths(root, without.clone());
    // Only when the value missing then is this option's: an optional one typed bare
    // (`metrics create --name ROAS --format`) keeps clap's error, though another value is missing.
    let names_it = |missing: &str| missing == long || missing.starts_with(&format!("{long} "));
    match root.clone().try_get_matches_from(typed) {
        Err(err) if err.kind() == ErrorKind::MissingRequiredArgument => match err.get(ContextKind::InvalidArg) {
            Some(ContextValue::Strings(missing)) if missing.iter().any(|missing| names_it(missing)) => Some(without),
            _ => None,
        },
        _ => None,
    }
}

/// `args` without a required option typed with an empty value (`--name ""`, `--name=`), which clap
/// takes, so that its value is asked for as when left out (decision sheet #61, VE-4126). `None`
/// when there is none, or where nothing can be asked ([`output::can_show_menu`]).
pub fn without_empty_option(root: &clap::Command, args: &[OsString], typed: &[OsString]) -> Option<Vec<OsString>> {
    use clap::parser::ValueSource;
    if !output::can_show_menu() {
        return None;
    }
    let matches = root.clone().ignore_errors(true).try_get_matches_from(typed).ok()?;
    let (mut command, mut matched) = (root, &matches);
    while let Some((name, sub)) = matched.subcommand() {
        command = command.find_subcommand(name)?;
        matched = sub;
    }
    let empty = command.get_arguments().find(|arg| {
        arg.is_required_set()
            && arg.get_long().is_some()
            && matched.value_source(arg.get_id().as_str()) == Some(ValueSource::CommandLine)
            && matched
                .try_get_raw(arg.get_id().as_str())
                .ok()
                .flatten()
                .is_some_and(|mut values| values.all(|value| value.is_empty()))
    })?;
    let long = format!("--{}", empty.get_long()?);
    let with_value = format!("{long}=");
    // `args_override_self`: the last occurrence wins, and it is empty, so every earlier one goes too, or an
    // overridden `--name=Old` would come back once the empty one is removed.
    let mut without = Vec::with_capacity(args.len());
    let (mut removed, mut words) = (false, args.iter());
    while let Some(arg) = words.next() {
        if arg == "--" {
            without.push(arg.clone());
            without.extend(words.cloned());
            break;
        }
        if arg.to_str().is_some_and(|text| text.starts_with(&with_value)) {
            removed = true;
        } else if arg == OsString::from(&long).as_os_str() {
            words.next();
            removed = true;
        } else {
            without.push(arg.clone());
        }
    }
    if !removed {
        return None;
    }
    Some(without)
}

/// What the words leave out of the command they run.
struct LeftOut<'a> {
    /// The command the words run.
    command: &'a clap::Command,
    /// The command as the tree names it: `["vendo", "destinations", "get"]` for `vendo int get`.
    path: Vec<&'a str>,
    /// The required values not given, in clap's order.
    args: Vec<&'a clap::Arg>,
    /// The values the command was given (`sources create --app <appId>`).
    given: clap::ArgMatches,
    /// `--profile` and `--debug`, wherever they were typed.
    profile: Option<String>,
    debug: bool,
}

/// What `typed` leaves out, read from clap's partial matches (`ignore_errors`); `None` when it leaves
/// out no required value.
fn left_out<'a>(root: &'a clap::Command, typed: &[OsString]) -> Option<LeftOut<'a>> {
    let matches = root.clone().ignore_errors(true).try_get_matches_from(typed).ok()?;
    let profile = matches.try_get_one::<String>("profile").ok().flatten().cloned();
    let debug = matches.try_get_one::<bool>("debug").ok().flatten().copied().unwrap_or(false);
    let (mut command, mut matched, mut path) = (root, &matches, vec![root.get_name()]);
    while let Some((name, sub)) = matched.subcommand() {
        command = command.find_subcommand(name)?;
        path.push(command.get_name());
        matched = sub;
    }
    let args: Vec<&clap::Arg> = command
        .get_arguments()
        .filter(|arg| arg.is_required_set() && !matched.contains_id(arg.get_id().as_str()))
        .collect();
    let given = matched.clone();
    (!args.is_empty()).then_some(LeftOut { command, path, args, given, profile, debug })
}

/// The error an `update` given no change ends with, said before anything is asked (decision sheet
/// #58, VE-4126): which item to update matters only with a change to make. A change is any value
/// typed on the command line but the ones that only shape the output or the run (`--json`,
/// `--output`, `--dry-run`, `--profile`, `--debug`), an empty one not counted, as the command skips
/// it. The words are the command's own: `No updates provided` for metrics.
fn nothing_to_update(command: &str, run: &clap::Command, given: &clap::ArgMatches) -> Option<&'static str> {
    use clap::parser::ValueSource;
    if !command.ends_with(" update") {
        return None;
    }
    const NO_CHANGE: [&str; 5] = ["json", "output", "dry_run", "profile", "debug"];
    let changed = run.get_arguments().map(clap::Arg::get_id).any(|id| {
        !NO_CHANGE.contains(&id.as_str())
            && given.value_source(id.as_str()) == Some(ValueSource::CommandLine)
            && match given.try_get_raw(id.as_str()) {
                Ok(Some(mut values)) => values.any(|value| !value.is_empty()),
                _ => false,
            }
    });
    match (changed, command) {
        (true, _) => None,
        (false, "metrics update") => Some("No updates provided"),
        (false, _) => Some("Nothing to update — pass at least one flag."),
    }
}

/// The client the lists and the command need, checked before anything is asked: the API key (the
/// error a command gives without one, or for a `VENDO_PROFILE` that names no profile), and for a
/// command that cannot run without an account ([`needs_account`]) the account (the client's own
/// error), whichever of its values are asked: there is no point asking what cannot run.
fn ready(ctx: &Ctx, command: &str) -> anyhow::Result<Client> {
    let client = ctx.client()?;
    if needs_account(command) {
        client.require_account()?;
    }
    Ok(client)
}

/// Whether `command` (as the tree names it after `vendo`) cannot run without an account: a command
/// of a group whose requests go to the account (`/accounts/{acct}/…`: apps, sources, destinations,
/// jobs, models and the dictionary; VE-3881), by command, not by the value asked, so `destinations
/// create --dest-app <id>` needs one before its data type and path are asked too, and `dictionary
/// search` before its question. `apps create` is left out: the platforms it asks for first are the
/// key's (the catalog route needs no account), so it lists them without one. So are the metrics,
/// the catalog and measurement, whose routes are the key's.
fn needs_account(command: &str) -> bool {
    const ACCOUNT_GROUPS: [&str; 6] = ["apps", "sources", "destinations", "jobs", "models", "dictionary"];
    let group = command.split(' ').next().unwrap_or_default();
    ACCOUNT_GROUPS.contains(&group) && command != "apps create"
}

/// Ends the CLI with `err` as the command would end with it: `Error: …`, or with `--json` the JSON
/// error, exit 1.
fn fail(err: &anyhow::Error, json: bool) -> ! {
    output::set_json_errors(json);
    output::report_error(err);
    std::process::exit(1)
}

/// A row of the account's, chosen from the list behind the spinner its list command shows
/// (`Fetching sources...`): answered as its short ID and name.
async fn choose_listed(client: &Client, listed: Listed, only: Option<Only>, title: &str, json: bool) -> Option<Value> {
    let fetching = format!("Fetching {}...", listed.plural());
    let (mut rows, cut) =
        output::run_loading(&fetching, listed.rows(client)).await.unwrap_or_else(|err| fail(&err.into(), json));
    if rows.is_empty() {
        nothing_to_choose(listed.plural(), listed.create(), json);
    }
    if let Some(only) = only {
        rows.retain(|row| (only.fits)(row));
        if rows.is_empty() {
            fail(&anyhow::anyhow!(only.what), json);
        }
    }
    let answer = |row: &Value| named(short_id(&Job(row).id()), &listed.name(row));
    let note = cut.then(|| shown_of("newest", short_ids::PAGE * short_ids::MAX_PAGES));
    // Typing filters by the whole name, which the row may cut short (decision sheet #74).
    let search = |row: &Value| listed.cells(row).join("  ");
    let cells = |row: &Value| fitted_name(listed.cells(row));
    let chosen = choose_searching(title, listed.plural(), &rows, note, cells, Some(search), answer)?;
    Some(rows[chosen].clone())
}

/// The job `vendo jobs tail` typed with no target follows (decision sheet #70, VE-4126): one of the
/// queued, pending or running jobs, chosen from a list titled `vendo jobs tail` where the group menu
/// opens. `None` elsewhere, and the target error stays; none running is `No running jobs to tail.`, exit 1.
pub async fn choose_running_job(client: &Client) -> Option<String> {
    if !output::can_show_menu() {
        return None;
    }
    let only = Only {
        what: "No running jobs to tail.",
        fits: |row| matches!(Job(row).text("status").unwrap_or_default().as_str(), "queued" | "pending" | "running"),
    };
    let row = choose_listed(client, Listed::Jobs, Some(only), "vendo jobs tail", false).await?;
    Some(Job(&row).id())
}

/// The rows a list for a missing value keeps, where the command refuses the others (decision sheet
/// #54, VE-4126): `what` says so when none is left (`No active apps that can be sources.`), exit 1.
#[derive(Clone, Copy)]
struct Only {
    what: &'static str,
    fits: fn(&Value) -> bool,
}

/// The rows a value of `command` (as the tree names it after `vendo`) can be, by the value's clap ID:
/// `sources create --app` an active app that can be a source, `destinations create --dest-app` one
/// that can be a destination, `pause` an active item, `resume` a paused one, `jobs cancel` a queued,
/// pending or running job (what vendo-web-v2's `jobs/cancel.ts` cancels), `metrics activate` a draft.
/// `None`: every row, as the list command lists them.
fn narrowed(command: &str, value: &str) -> Option<Only> {
    fn text(row: &Value, key: &str) -> String {
        Job(row).text(key).unwrap_or_default()
    }
    fn active(row: &Value) -> bool {
        text(row, "state") == "active"
    }
    let only = |what, fits| Some(Only { what, fits });
    match (command, value) {
        ("sources create", "app") => {
            only("No active apps that can be sources.", |row| active(row) && role_label(row).contains("source"))
        }
        ("destinations create", "dest_app") => only("No active apps that can be destinations.", |row| {
            active(row) && role_label(row).contains("destination")
        }),
        (command, "id") if command.ends_with(" pause") => only("Nothing active to pause.", active),
        (command, "id") if command.ends_with(" resume") => {
            only("Nothing paused to resume.", |row| text(row, "state") == "inactive")
        }
        ("jobs cancel", "job_id") => only("No queued or running jobs to cancel.", |row| {
            matches!(text(row, "status").as_str(), "queued" | "pending" | "running")
        }),
        ("metrics activate", "id") => only("No draft metrics to activate.", |row| text(row, "status") == "draft"),
        _ => None,
    }
}

/// Ends the CLI when a list for a missing value has nothing in it (decision sheet #55, VE-4126):
/// `No apps yet. Create one with `vendo apps create`.` where a command creates one, else
/// `No jobs to choose from.`, exit 1 with nothing run: the account has none, which no usage fixes.
fn nothing_to_choose(plural: &str, create: Option<&str>, json: bool) -> ! {
    let message = match create {
        Some(create) => format!("No {plural} yet. Create one with `{create}`."),
        None => format!("No {plural} to choose from."),
    };
    fail(&anyhow::anyhow!(message), json)
}

/// How the answered line names a chosen row: its ID, then its name in brackets when it has one.
pub(crate) fn named(id: String, name: &str) -> String {
    if name.is_empty() { id } else { format!("{id} ({name})") }
}

/// The note after a cut list's hint: `newest 500 shown`, `first 500 shown` for a list not in the
/// order rows were made (Q6's wording, open for Yalcin).
fn shown_of(which: &str, count: usize) -> String {
    format!("{which} {count} shown")
}

/// A dictionary entry (Q11's default, open for Yalcin): first its subject type, from the ones the
/// server accepts ([`SUBJECT_TYPES`], event first), titled `vendo dictionary get · subject type`; then
/// one of that type's entries as `vendo dictionary list --type <type>` lists them, behind its spinner
/// (`Fetching dictionary...`), in the route's order, up to the pages of a short-ID lookup (with more,
/// the hint says the first are shown), each as its name (the table's dash for none) and subject ID.
/// Answered as the subject ID, whole, then the name: the dictionary's IDs are no short IDs. A subject
/// type with no entries says so and opens the subject types again (decision sheet #68, VE-4126).
async fn choose_dictionary_entry(client: &Client, title: &str, json: bool) -> Option<String> {
    let as_text = |subject_type: &&str| subject_type.to_string();
    let types_title = format!("{title} · subject type");
    let mut cursor = 0;
    loop {
        let rows: Vec<ValueRow> =
            SUBJECT_TYPES.iter().map(|t| ValueRow { shown: as_text(t), answer: as_text(t), search: None }).collect();
        let at = output::choose_value(&types_title, &rows, None, cursor)?;
        let subject_type = SUBJECT_TYPES[at];
        let page = |offset: usize| async move {
            let res =
                dictionary::list(client, subject_type.into(), None, short_ids::PAGE.to_string(), offset.to_string())
                    .await?;
            let rows = payload(&res).as_array().cloned().unwrap_or_default();
            let more = res.pointer("/meta/pagination/hasMore").and_then(Value::as_bool).unwrap_or(false);
            Ok((rows, more))
        };
        let (entries, cut) = output::run_loading("Fetching dictionary...", listed_rows("subjectId", page))
            .await
            .unwrap_or_else(|err| fail(&err.into(), json));
        if entries.is_empty() {
            // Back to the subject types, on the one just tried (decision sheet #68, VE-4126).
            eprintln!("No {subject_type} entries yet. Choose another subject type.");
            cursor = at;
            continue;
        }
        let text = |entry: &Value, key: &str| Job(entry).text(key).filter(|text| !text.is_empty());
        let subject_id = |entry: &Value| text(entry, "subjectId").unwrap_or_default();
        let cells = |entry: &Value| vec![text(entry, "displayName").unwrap_or_else(|| "—".into()), subject_id(entry)];
        let answer = |entry: &Value| named(subject_id(entry), &text(entry, "displayName").unwrap_or_default());
        let note = cut.then(|| shown_of("first", short_ids::PAGE * short_ids::MAX_PAGES));
        let chosen = choose(title, &format!("{subject_type} entries"), &entries, note, cells, answer)?;
        return Some(subject_id(&entries[chosen]));
    }
}

/// The app a typed `--app` names (a full ID, or a short one looked up as the command looks it up,
/// VE-3831), read as `vendo apps get` reads it. A short ID that several apps' IDs start with, or an
/// app that cannot be read (not found, the API unreachable), is that error, exit 1 (Q3's default).
async fn typed_app(client: &Client, typed: &str, json: bool) -> Value {
    let read = async {
        let id = short_ids::resolve(client, Listing::Apps, typed).await?;
        let res = client.get(&format!("/apps/{id}"), &[]).await?;
        anyhow::Ok(payload(&res).clone())
    };
    output::run_loading("Fetching app...", read).await.unwrap_or_else(|err| fail(&err, json))
}

/// A platform, chosen from the list `vendo catalog list` shows by default (with `all`, the one
/// `--all` shows): its app type.
async fn choose_platform(client: &Client, title: &str, all: bool, json: bool) -> Option<Value> {
    let platforms = output::run_loading("Fetching catalog...", platforms(client, all))
        .await
        .unwrap_or_else(|err| fail(&err.into(), json));
    let app_type = |platform: &Value| Job(platform).text("appType").unwrap_or_default();
    let cells = |platform: &Value| {
        let text = |key: &str| Job(platform).text(key).unwrap_or_default();
        vec![text("displayName"), app_type(platform), text("category"), catalog::roles(platform)]
    };
    if platforms.is_empty() {
        nothing_to_choose("platforms", None, json);
    }
    let chosen = choose(title, "platforms", &platforms, None, cells, app_type)?;
    Some(platforms[chosen].clone())
}

/// The role `apps create` takes for `platform` when its `--role` would fail (decision sheet #66,
/// VE-4126): the platform's own roles (`destination`) when it supports some and source is not one of
/// them, and neither `--role` nor `--permissions` was typed (`--role` defaults to source). `None`
/// leaves the command as typed.
fn own_role(platform: &Value, given: &clap::ArgMatches) -> Option<String> {
    use clap::parser::ValueSource;
    let typed = |id: &str| given.value_source(id) == Some(ValueSource::CommandLine);
    if typed("role") || typed("permissions") {
        return None;
    }
    let roles: Vec<&str> = platform.get("supportedRoles")?.as_array()?.iter().filter_map(Value::as_str).collect();
    (!roles.is_empty() && !roles.contains(&"source")).then(|| roles.join(","))
}

/// The profile `--profile` typed with no name stands for (VE-3892): one of the saved profiles, chosen
/// from [`choose_profile`]'s list titled `title` (`vendo --profile`, `vendo apps list --profile`). The
/// marker is on the profile the command would use without the flag (`VENDO_PROFILE`'s, else the active
/// one). `None` where the list cannot open, and with no profile saved, which it says first, as a list
/// for a missing value with nothing in it says it: the usage error follows. Where the list cannot open
/// the config is not read either (VE-3892 review): reading migrates a legacy flat config and saves it
/// ([`crate::config::ConfigStore::read`]), and the usage error must come as before, with nothing read.
pub fn profile(title: &str) -> Option<String> {
    if !output::can_show_menu() {
        return None;
    }
    choose_profile(title, &Ctx::new(None, false).store.profile_summaries())
}

/// One of `profiles`, chosen from an arrow-key list titled `title` where the group menu opens
/// ([`output::can_show_menu`]), as a list for a missing value is ([`choose`], [`output::choose_value`]:
/// type-to-filter, Esc, Ctrl-C, Ctrl-D and a hang-up leaving quietly). Each row: `*` on the active
/// profile as `vendo profile list` marks it, the name, the account ID (`no account` for none, as the
/// profile list says) and the base URL's host, left out for the default one ([`shown_host`]).
/// Answered as the name. `None` where the list cannot open, and with no profiles, which it says
/// (`No profiles to choose from.`).
pub fn choose_profile(title: &str, profiles: &[ProfileSummary]) -> Option<String> {
    if !output::can_show_menu() {
        return None;
    }
    let cells = |profile: &ProfileSummary| {
        let marker = if profile.active { '*' } else { ' ' };
        let account = profile.account_id.clone().unwrap_or_else(|| "no account".into());
        let host = Some(shown_host(profile)).filter(|host| !host.is_empty()).map(str::to_string);
        [vec![format!("{marker} {}", profile.name), account], host.into_iter().collect()].concat()
    };
    let at = choose(title, "profiles", profiles, None, cells, |profile| profile.name.clone())?;
    Some(profiles[at].name.clone())
}

/// The index of the one of `items` chosen in the list titled `title`, each shown as its `cells` and
/// answered as `answer`; `cut`, the note after the hint, when the list holds only some
/// ([`shown_of`]). With none to choose from it says so (`No apps to choose from.`) and is `None`:
/// the usage error follows.
fn choose<T>(
    title: &str,
    plural: &str,
    items: &[T],
    cut: Option<String>,
    cells: impl Fn(&T) -> Vec<String>,
    answer: impl Fn(&T) -> String,
) -> Option<usize> {
    choose_searching(title, plural, items, cut, cells, None::<fn(&T) -> String>, answer)
}

/// [`choose`] with `search`, the text typing filters each item by when its row shows less than it
/// holds (a name cut to `…`, [`fitted_name`]).
fn choose_searching<T>(
    title: &str,
    plural: &str,
    items: &[T],
    cut: Option<String>,
    cells: impl Fn(&T) -> Vec<String>,
    search: Option<impl Fn(&T) -> String>,
    answer: impl Fn(&T) -> String,
) -> Option<usize> {
    if items.is_empty() {
        eprintln!("No {plural} to choose from.");
        return None;
    }
    let shown = padded(items.iter().map(cells).collect());
    let rows: Vec<ValueRow> = shown
        .into_iter()
        .zip(items)
        .map(|(shown, item)| ValueRow {
            shown,
            answer: answer(item),
            search: search.as_ref().map(|search| search(item)),
        })
        .collect();
    output::choose_value(title, &rows, cut.as_deref(), 0)
}

/// The rows of a list: each cell padded to its column's width in the columns the screen gives it
/// (`unicode-width`: a wide character such as 東 takes two, so a name in Japanese keeps the columns
/// after it in line, as the tables keep them), two spaces apart as the tables' columns are, the last
/// column as it is. Plain text: typing filters by what the row shows. A selectable list's rows and its
/// action menu are padded so too (VE-3894, `crate::browse`).
pub(crate) fn padded(rows: Vec<Vec<String>>) -> Vec<String> {
    use unicode_width::UnicodeWidthStr;
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..columns)
        .map(|i| rows.iter().filter_map(|row| row.get(i)).map(|cell| cell.width()).max().unwrap_or(0))
        .collect();
    rows.into_iter()
        .map(|row| {
            let last = row.len().saturating_sub(1);
            let cells = row.into_iter().enumerate();
            let cells = cells.map(|(i, cell)| {
                let pad = if i < last { widths[i].saturating_sub(cell.width()) } else { 0 };
                cell + &" ".repeat(pad)
            });
            cells.collect::<Vec<_>>().join("  ")
        })
        .collect()
}

/// The rows of a paged list in its route's order (the account's lists newest first: `created_at`
/// descending, models and metrics too), each once by its `key` (`id`, a dictionary entry's
/// `subjectId`): up to [`short_ids::MAX_PAGES`] pages of [`short_ids::PAGE`], the bounds of a
/// short-ID lookup, each read by `page` from its offset; and whether there were more than that.
async fn listed_rows<F, Page>(key: &str, page: F) -> Result<(Vec<Value>, bool), ApiError>
where
    F: Fn(usize) -> Page,
    Page: std::future::Future<Output = Result<(Vec<Value>, bool), ApiError>>,
{
    let mut listed: Vec<Value> = Vec::new();
    for at in 0..short_ids::MAX_PAGES {
        let (rows, more) = page(at * short_ids::PAGE).await?;
        let read = rows.len();
        for row in rows {
            // A row inserted between two page reads moves the next page down, so the same row can
            // come back at its top.
            let id = row.get(key).and_then(Value::as_str);
            if id.is_some_and(|id| !listed.iter().any(|seen| seen.get(key).and_then(Value::as_str) == Some(id))) {
                listed.push(row);
            }
        }
        if !more || read == 0 {
            return Ok((listed, false));
        }
    }
    Ok((listed, true))
}

/// The platforms ready to connect: `GET /catalog` with no query, which leaves out the ones on
/// request, as `vendo catalog list` asks for them; with `all`, every platform, as
/// `vendo catalog list --all` asks (`include_request_access=true`). One response, sorted by name.
async fn platforms(client: &Client, all: bool) -> Result<Vec<Value>, ApiError> {
    let query = [("include_request_access", all.then(|| "true".to_string()))];
    let res = client.get("/catalog", &query).await?;
    Ok(payload(&res).as_array().cloned().unwrap_or_default())
}

/// `path` with a leading `~` (alone or before `/`) as `home`, as a shell expands it; any other path,
/// `~user/…` too, as typed.
fn expand_home(path: &str, home: &std::path::Path) -> String {
    match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{}{rest}", home.display()),
        _ => path.to_string(),
    }
}

/// `args` with each answered value where it would have been typed: an option as one word,
/// `--type=shopify`, before a `--` if one was typed, else at the end; an argument at the end, after
/// a `--` when it starts with `-` and none was typed (an ID never does).
fn with_values(args: &[OsString], answers: &[(&clap::Arg, String)]) -> Vec<OsString> {
    let mut args = args.to_vec();
    let separator = |args: &[OsString]| args.iter().skip(1).position(|arg| arg == "--").map(|at| at + 1);
    for (arg, value) in answers {
        match arg.get_long() {
            Some(long) => {
                let at = separator(&args).unwrap_or(args.len());
                args.insert(at, format!("--{long}={value}").into());
            }
            None => {
                if value.starts_with('-') && separator(&args).is_none() {
                    args.push("--".into());
                }
                args.push(value.into());
            }
        }
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    /// Every command in the tree, hidden ones too, as typed after `vendo`, with the IDs of the values
    /// it requires.
    fn commands(cmd: &clap::Command, path: &[&str], found: &mut Vec<(String, Vec<String>)>) {
        for sub in cmd.get_subcommands().filter(|sub| sub.get_name() != "help") {
            let path = [path, &[sub.get_name()]].concat();
            if sub.has_subcommands() {
                commands(sub, &path, found);
            } else {
                let required = sub.get_arguments().filter(|arg| arg.is_required_set());
                found.push((path.join(" "), required.map(|arg| arg.get_id().to_string()).collect()));
            }
        }
    }

    #[test]
    fn the_typed_line_quotes_what_a_shell_would_split() {
        let line = typed_line(&os(&["/usr/local/bin/vendo", "apps", "create", "--type=shopify", "--name=Menu Shop"]));
        assert_eq!(line, "vendo apps create --type=shopify '--name=Menu Shop'");
        assert_eq!(typed_line(&os(&["vendo", "dictionary", "search", "it's"])), "vendo dictionary search 'it'\\''s'");
        assert_eq!(typed_line(&os(&["vendo", "dictionary", "get", "東京"])), "vendo dictionary get 東京");
    }

    #[test]
    fn a_leading_tilde_is_home() {
        let home = std::path::Path::new("/home/ana");
        assert_eq!(expand_home("~/tasks.json", home), "/home/ana/tasks.json");
        assert_eq!(expand_home("~", home), "/home/ana");
        for typed in ["tasks.json", "./~/tasks.json", "~ana/tasks.json", "/tmp/~"] {
            assert_eq!(expand_home(typed, home), typed);
        }
    }

    #[test]
    fn every_required_value_is_asked_for() {
        let mut found = Vec::new();
        commands(&crate::cli::command(), &[], &mut found);
        let requiring: Vec<&(String, Vec<String>)> =
            found.iter().filter(|(_, required)| !required.is_empty()).collect();
        let values: usize = requiring.iter().map(|(_, required)| required.len()).sum();
        assert_eq!((requiring.len(), values, VALUES.len()), (35, 41, 41), "{requiring:?}");
        for (command, required) in &requiring {
            for id in required {
                assert!(asked_by(command, id).is_some(), "{command}: the required {id} has no row in VALUES");
            }
        }
        for (i, (command, value, _)) in VALUES.iter().enumerate() {
            let required = found.iter().find(|(c, _)| c == command).map(|(_, required)| required);
            assert!(required.is_some_and(|r| r.iter().any(|id| id == value)), "{command} {value} is no required value");
            assert!(!VALUES[..i].iter().any(|(c, v, _)| c == command && v == value), "{command} {value} twice");
        }
        // The type of an app goes with an app of the same command's, asked for before it (clap's
        // order) from the account's apps when it is not typed.
        for (command, value, ask) in VALUES {
            let Ask::TypeOfApp(app) = ask else { continue };
            let required = &found.iter().find(|(c, _)| c == command).unwrap().1;
            let at = |id: &str| required.iter().position(|r| r == id);
            assert!(
                matches!((at(app), at(value)), (Some(app_at), Some(value_at)) if app_at < value_at),
                "{command}: {app} is not required before {value}"
            );
            assert_eq!(asked_by(command, app), Some(Ask::Listed(Listed::Apps)), "{command} {app}");
        }
    }

    #[test]
    fn the_account_is_needed_by_command_not_by_the_value_asked() {
        let mut found = Vec::new();
        commands(&crate::cli::command(), &[], &mut found);
        let needing: Vec<&str> = found
            .iter()
            .filter(|(command, required)| !required.is_empty() && needs_account(command))
            .map(|(command, _)| command.as_str())
            .collect();
        // Every command of apps (but `apps create`, whose platforms are the key's), sources,
        // destinations, jobs, models and the dictionary; none of the catalog, metrics or measurement.
        assert_eq!(
            needing,
            [
                "apps get",
                "apps pause",
                "apps resume",
                "apps delete",
                "apps update",
                "sources get",
                "sources sync",
                "sources pause",
                "sources resume",
                "sources delete",
                "sources create",
                "sources update",
                "destinations get",
                "destinations sync",
                "destinations refresh-source",
                "destinations pause",
                "destinations resume",
                "destinations delete",
                "destinations create",
                "destinations update",
                "jobs get",
                "jobs cancel",
                "dictionary search",
                "dictionary get",
                "models get",
            ]
        );
    }

    #[test]
    fn the_data_types_are_the_6_current_ones_each_once() {
        let mut distinct = DATA_TYPES.to_vec();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), 6);
    }

    /// [`LeftOut`] as plain values: the path, the values' IDs, `--profile` and `--debug`.
    type Left = (Vec<String>, Vec<String>, Option<String>, bool);

    fn left_out_of(args: &[&str]) -> Option<Left> {
        let root = crate::cli::command();
        let LeftOut { path, args, profile, debug, .. } = left_out(&root, &os(args))?;
        let ids = args.iter().map(|arg| arg.get_id().to_string()).collect();
        Some((path.iter().map(|word| word.to_string()).collect(), ids, profile, debug))
    }

    #[test]
    fn the_values_left_out_are_the_required_ones_not_typed_in_clap_order() {
        let path = |words: &[&str]| words.iter().map(|word| word.to_string()).collect::<Vec<_>>();
        let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        assert_eq!(
            left_out_of(&["vendo", "apps", "create", "--role", "destination"]),
            Some((path(&["vendo", "apps", "create"]), ids(&["app_type", "name"]), None, false))
        );
        assert_eq!(
            left_out_of(&["vendo", "apps", "create", "--name", "Shop"]),
            Some((path(&["vendo", "apps", "create"]), ids(&["app_type"]), None, false))
        );
        // The tree's names, not the aliases typed; the global options wherever they were typed.
        assert_eq!(
            left_out_of(&["vendo", "int", "get", "--profile", "beta", "--debug"]),
            Some((path(&["vendo", "destinations", "get"]), ids(&["id"]), Some("beta".into()), true))
        );
        assert_eq!(
            left_out_of(&["vendo", "--profile", "beta", "apps", "delete", "--yes"]),
            Some((path(&["vendo", "apps", "delete"]), ids(&["id"]), Some("beta".into()), false))
        );
        assert_eq!(
            left_out_of(&["vendo", "int", "create", "--source-app", "a1"]),
            Some((
                path(&["vendo", "destinations", "create"]),
                ids(&["dest_app", "data_type", "config_file"]),
                None,
                false
            ))
        );
        assert_eq!(
            left_out_of(&["vendo", "sources", "create", "--app", "a1"]),
            Some((path(&["vendo", "sources", "create"]), ids(&["sync_type"]), None, false))
        );
        // What was given, for the value that goes with it: the app whose type is asked for.
        let root = crate::cli::command();
        let given = left_out(&root, &os(&["vendo", "sources", "create", "--app", "a1b2c3d4"])).unwrap().given;
        assert_eq!(given.try_get_one::<String>("app").unwrap().map(String::as_str), Some("a1b2c3d4"));
        // Nothing left out, or nothing to ask in an optional value.
        assert_eq!(left_out_of(&["vendo", "apps", "get", "a1"]), None);
        assert_eq!(left_out_of(&["vendo", "jobs", "tail"]), None);
    }

    #[test]
    fn answers_go_where_they_would_have_been_typed() {
        let root = crate::cli::command();
        let create = root.find_subcommand("apps").unwrap().find_subcommand("create").unwrap();
        let get = root.find_subcommand("apps").unwrap().find_subcommand("get").unwrap();
        let arg = |cmd: &clap::Command, id: &str| cmd.get_arguments().find(|arg| arg.get_id() == id).unwrap().clone();
        let (app_type, name, id) = (arg(create, "app_type"), arg(create, "name"), arg(get, "id"));
        let words = |args: Vec<OsString>| args.into_iter().map(|arg| arg.into_string().unwrap()).collect::<Vec<_>>();
        // Options as one word each, in order, at the end.
        assert_eq!(
            words(with_values(
                &os(&["vendo", "apps", "create", "--json"]),
                &[(&app_type, "shopify".into()), (&name, "-My Shop".into())]
            )),
            ["vendo", "apps", "create", "--json", "--type=shopify", "--name=-My Shop"]
        );
        // Before a `--`.
        assert_eq!(
            words(with_values(&os(&["vendo", "apps", "create", "--", "x"]), &[(&app_type, "shopify".into())])),
            ["vendo", "apps", "create", "--type=shopify", "--", "x"]
        );
        // An argument at the end, after a `--` when it starts with `-` and none was typed.
        assert_eq!(
            words(with_values(&os(&["vendo", "apps", "get", "--json"]), &[(&id, "a1b2".into())])),
            ["vendo", "apps", "get", "--json", "a1b2"]
        );
        assert_eq!(
            words(with_values(&os(&["vendo", "apps", "get"]), &[(&id, "-a1".into())])),
            ["vendo", "apps", "get", "--", "-a1"]
        );
        assert_eq!(
            words(with_values(&os(&["vendo", "apps", "get", "--"]), &[(&id, "-a1".into())])),
            ["vendo", "apps", "get", "--", "-a1"]
        );
    }

    #[test]
    fn each_list_shows_the_columns_its_table_tells_rows_apart_by() {
        use serde_json::json;
        let id = "5e6f7a8b-0000-4000-8000-000000000001";
        let source = json!({ "id": id, "appName": "Demo Shop", "syncType": "shopify", "integrationStatus": "healthy" });
        assert_eq!(Listed::Sources.cells(&source), ["5e6f7a8b...", "Demo Shop", "shopify", "healthy"]);
        assert_eq!(Listed::Sources.name(&source), "Demo Shop");
        // A source without its app's name: the table's dash in the row, the short ID alone answered.
        let bare = json!({ "id": id, "syncType": "shopify", "appName": null });
        assert_eq!(Listed::Sources.cells(&bare), ["5e6f7a8b...", "—", "shopify", ""]);
        assert_eq!(Listed::Sources.name(&bare), "");
        let destination = json!({
            "id": id, "sourceAppName": "Demo Shop", "destinationAppName": "Demo Warehouse", "dataType": "events",
            "status": "active",
        });
        assert_eq!(
            Listed::Destinations.cells(&destination),
            ["5e6f7a8b...", "Demo Shop → Demo Warehouse", "events", "active"]
        );
        assert_eq!(Listed::Destinations.name(&destination), "Demo Shop → Demo Warehouse");
        // A missing app is the table's dash; with neither, the short ID alone is answered.
        let one = json!({ "id": id, "destinationAppName": "W", "dataType": "audiences" });
        assert_eq!(Listed::Destinations.cells(&one), ["5e6f7a8b...", "— → W", "audiences", ""]);
        assert_eq!(Listed::Destinations.name(&one), "— → W");
        let none = json!({ "id": id, "sourceAppName": "", "dataType": "events" });
        assert_eq!(Listed::Destinations.cells(&none)[1], "— → —");
        assert_eq!(Listed::Destinations.name(&none), "");
        let app = json!({ "id": id, "displayName": "Menu Shop", "appType": "shopify", "roles": ["source"], "state": "active" });
        assert_eq!(Listed::Apps.cells(&app), ["5e6f7a8b...", "Menu Shop", "shopify", "source", "active"]);
        assert_eq!(Listed::Apps.name(&app), "Menu Shop");
        // A job: type, platform, status and when it started (or was created); it has no name.
        let ago = (jiff::Timestamp::now() - jiff::SignedDuration::from_mins(130)).strftime("%Y-%m-%dT%H:%M:%S%.3fZ");
        let job = json!({
            "id": id, "jobType": "import", "connectorType": "shopify", "status": "running", "startedAt": ago.to_string(),
        });
        assert_eq!(Listed::Jobs.cells(&job), ["5e6f7a8b...", "import", "shopify", "running", "2h ago"]);
        assert_eq!(Listed::Jobs.name(&job), "import, shopify");
        let queued = json!({ "id": id, "jobType": "export", "status": "queued", "startedAt": null, "createdAt": ago.to_string() });
        assert_eq!(Listed::Jobs.cells(&queued), ["5e6f7a8b...", "export", "—", "queued", "2h ago"]);
        // No platform, no time, or an empty one, as the table: its dash, plain.
        let bare = json!({ "id": id, "jobType": "export", "connectorType": null, "status": "queued", "startedAt": "", "createdAt": ago.to_string() });
        assert_eq!(Listed::Jobs.cells(&bare), ["5e6f7a8b...", "export", "—", "queued", "—"]);

        let model = json!({ "id": id, "name": "orders_clean", "modelType": "sql", "isValid": true });
        assert_eq!(Listed::Models.cells(&model), ["5e6f7a8b...", "orders_clean", "sql", "yes"]);
        assert_eq!(Listed::Models.name(&model), "orders_clean");
        let invalid = json!({ "id": id, "name": "ltv", "modelType": "bqml", "isValid": null });
        assert_eq!(Listed::Models.cells(&invalid), ["5e6f7a8b...", "ltv", "bqml", "no"]);
        let metric = json!({ "id": id, "name": "ROAS", "format": "multiplier", "status": "draft" });
        assert_eq!(Listed::Metrics.cells(&metric), ["5e6f7a8b...", "ROAS", "multiplier", "draft"]);
        assert_eq!(Listed::Metrics.name(&metric), "ROAS");
        // A methodology: name, the table's scope words and click-path model.
        let system = json!({ "id": id, "name": "Last Click", "is_system": true, "click_path_model": "last_click" });
        assert_eq!(Listed::Methodologies.cells(&system), ["5e6f7a8b...", "Last Click", "system", "last_click"]);
        assert_eq!(Listed::Methodologies.name(&system), "Last Click");
        let account = json!({ "id": id, "name": "Blended", "is_system": null, "click_path_model": "linear" });
        assert_eq!(Listed::Methodologies.cells(&account)[2], "account");
    }

    #[test]
    fn a_chosen_row_is_answered_by_its_id_then_its_name_and_a_cut_list_says_which_rows_it_shows() {
        assert_eq!(named("5e6f7a8b...".into(), "Menu Shop"), "5e6f7a8b... (Menu Shop)");
        assert_eq!(named("9f8e7d6c5b4a39281706f5e4d3c2b1a0".into(), ""), "9f8e7d6c5b4a39281706f5e4d3c2b1a0");
        assert_eq!(shown_of("newest", 500), "newest 500 shown");
        assert_eq!(shown_of("first", 500), "first 500 shown");
    }

    #[test]
    fn list_rows_pad_each_column_but_the_last() {
        let rows = vec![
            vec!["a1b2c3d4...".into(), "Menu Shop".into(), "shopify".into(), "active".into()],
            vec!["e5f6a7b8...".into(), "Analytics BQ".into(), "bigquery".into(), "inactive".into()],
            vec!["0c0d0e0f...".into(), "".into(), "bigquery".into(), "active".into()],
        ];
        assert_eq!(
            padded(rows),
            [
                "a1b2c3d4...  Menu Shop     shopify   active",
                "e5f6a7b8...  Analytics BQ  bigquery  inactive",
                "0c0d0e0f...                bigquery  active",
            ]
        );
        // Widths in the screen's columns: é takes one, a wide character such as 東 two.
        assert_eq!(
            padded(vec![vec!["Café".into(), "x".into()], vec!["Shop".into(), "y".into()]]),
            ["Café  x", "Shop  y"]
        );
        assert_eq!(
            padded(vec![
                vec!["東京ストア本店".into(), "shopify".into(), "active".into()],
                vec!["Plain Name".into(), "bigquery".into(), "active".into()],
                vec!["大阪".into(), "meta_ads".into(), "inactive".into()],
            ]),
            [
                "東京ストア本店  shopify   active",
                "Plain Name      bigquery  active",
                "大阪            meta_ads  inactive",
            ]
        );
    }

    #[test]
    fn a_long_name_ends_in_an_ellipsis() {
        assert_eq!(shortened("Menu Shop", 32), "Menu Shop");
        let long = "a".repeat(40);
        assert_eq!(shortened(&long, 32), format!("{}…", "a".repeat(31)));
        assert_eq!(shortened("東京東京東京", 6), "東京…");
        let cells = fitted_name(vec!["id".into(), "b".repeat(33)]);
        assert_eq!(cells[1].chars().count(), 32);
    }
}
