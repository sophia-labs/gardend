//! Argument parsing and dispatch for the self-host verbs. `parse` answers
//! `None` only for plain `gardend` (the hosted cell, `gardend cell`) and the
//! older `--version` / `--check-update` / `update`, which keep their old path.
//! Any other unknown verb is a usage error: it never boots an engine.

use super::chat;
use super::index::{self, IndexArgs};
use super::load::{self, LoadArgs};
use super::service::{self, ServiceArgs};
use super::tokens::{self, TokenCreateArgs, GRANT_PROFILES};
use super::{
    ensure_profile_dir, ensure_profile_key, open_url, process_env, resolve_home, resolve_port,
    resolve_profile_dir, serving_now, Env,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServeArgs {
    /// `--profile <dir>` (or `--profile-dir <dir>`).
    pub profile: Option<String>,
    pub port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Help(Option<String>),
    Serve(ServeArgs),
    /// `gardend cell`: the hosted cell, configured by GARDEN_* variables;
    /// what plain `gardend` (no verb) does.
    Cell,
    /// `gardend home [--json]`: the profile the home rule picks, and why.
    Home {
        profile_dir: Option<String>,
        json: bool,
    },
    /// `gardend load`: stream an RDF file into a graph (bulk loader).
    Load(LoadArgs),
    /// `gardend index`: turn `find` on (and build its entity index) or off.
    Index(IndexArgs),
    Url(ServeArgs),
    TokenCreate(TokenCreateArgs),
    TokenList {
        profile_dir: Option<String>,
        json: bool,
    },
    TokenRevoke {
        id: String,
        profile_dir: Option<String>,
    },
    ServiceInstall(ServiceArgs),
    ServiceUninstall,
    ServiceStatus,
    /// `gardend service status <id>`: one supervised service.
    ServiceStatusOf {
        service: String,
        profile_dir: Option<String>,
    },
    /// `gardend chat key set`: the model key from standard input.
    ChatKeySet {
        profile_dir: Option<String>,
    },
    ChatKeyClear {
        profile_dir: Option<String>,
    },
    /// `gardend service env set NAME`: the value from standard input.
    ServiceEnvSet {
        name: String,
        service: Option<String>,
        profile_dir: Option<String>,
    },
    ServiceEnvUnset {
        name: String,
        service: Option<String>,
        profile_dir: Option<String>,
    },
    ServiceEnvList {
        service: Option<String>,
        profile_dir: Option<String>,
    },
    /// `gardend service enable|disable <id>`: whether gardend starts that
    /// service when it boots, for this profile.
    ServiceEnable {
        service: String,
        enabled: bool,
        /// `--grant <g> --graph <id>...`: the owner's consent to the named
        /// narrow grant a service's manifest requests (enable only).
        grant: Option<crate::local_service_host::ServiceGrant>,
        /// `--no-grant` (enable only): withdraw an earlier consent. Without
        /// it and without `--grant`, enable leaves the consent as it stands.
        withdraw: bool,
        profile_dir: Option<String>,
    },
    /// W6: the visitors' folder of a public Sophia.
    Visitors {
        action: VisitorsAction,
        profile_dir: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisitorsAction {
    Status,
    Off,
    On,
    List,
    Ban(String),
    Unban(String),
}

const HELP: &str = "\
gardend: the Sophia engine. Run your own Sophia with it.

  gardend serve [--profile <dir>] [--port <n>]
      Run Sophia on http://127.0.0.1:7674 and print the link to open.
  gardend cell
      Run as a hosted cell (one graph's engine behind a gateway, or the
      engine sophia-mcp starts), configured by GARDEN_* environment variables.
  gardend url [--profile <dir>] [--port <n>]
      Print that link again (it carries the profile's key).
  gardend token create --label <name> [--grant read-only|authoring|member|rdf-admin|grapevine|session-all]
                       [--graph <id>]... [--expires <duration>] [--profile <dir>] [--json]
  gardend token list [--profile <dir>] [--json]
  gardend token revoke <id> [--profile <dir>]
      Scoped, expiring tokens for other people, devices and agents
      (give agents --grant member).
  gardend service install [--profile <dir>] [--port <n>] [--print]
  gardend service uninstall | status
      Keep `gardend serve` running in the background (launchd on macOS,
      systemd --user on Linux).
  gardend service env set | unset <NAME> | list [--service <id>] [--profile <dir>]
      Settings and keys for the local services gardend runs (values read
      from standard input, kept in the profile, owner-only).
  gardend service enable | disable <id> [--profile <dir>]
      Start a local service with gardend, or not (Sophia Compute,
      `choreograph`, is off until you enable it).
  gardend chat key set | clear [--profile <dir>]
      The OpenRouter key chat uses (`service env set OPENROUTER_API_KEY`).
  gardend visitors status | off | on | list | ban <account> | unban <account> [--profile <dir>]
      A public Sophia's visitors' folder: turn visitor writing off or on at
      once, list who wrote, ban an account.
  gardend load --graph <id> [--profile <dir>] [--format nt|nq|ttl|trig] <file|->
      Stream a large RDF file (gzip too) into a graph, while no gardend
      serves the profile.
  gardend index --graph <id> [--profile <dir>] [--langs es,en] [--documents] [--off]
      Turn on `find` for a graph (search its RDF entities by meaning, in
      any language) and build its index; --off turns it off.
  gardend --version [--json] | --check-update | update

  gardend home [--profile <dir>] [--json]
      Print the profile (the Sophia home) the verbs use, and why.

The profile directory (the Sophia home) is --profile (or --profile-dir), else
SOPHIA_HOME, else SOPHIA_MCP_PROFILE_DIR or GARDEN_PROFILE_DIR, else the first
that exists of ~/sophia, the application-data profile (~/Library/Application
Support/Sophia on macOS, ~/.local/share/sophia on Linux, %LOCALAPPDATA%\\Sophia
on Windows) and ~/.sophia-mcp/profile, else ~/sophia. `sophia home` uses the
same rule. `gardend <verb> --help` says more. With no verb at all, gardend runs as a
hosted cell, like `gardend cell`; an unknown verb is an error (exit 2).
";

const SERVE_HELP: &str = "\
gardend serve [--profile <dir>] [--port <n>]

Runs Sophia for one profile on 127.0.0.1 and, once it is ready, prints

  Open Sophia: http://127.0.0.1:<port>/#key=<key>

  --profile <dir>  the profile (default: the home rule; `gardend home` names
                   it, `gardend --help` says the rule). Created if missing. An
                   unpacked \"Download my gardens\" folder is a profile.
  --port <n>       default GARDEN_LOOPBACK_PORT, else 7674.

The key is the profile's master key, kept in <profile>/selfhost-key.json so
the link survives restarts (delete the file and restart to rotate it). It opens
everything; give agents and other people `gardend token create --grant member`
tokens instead. A `ui/` folder next to the gardend binary is served as the app
when GARDEN_UI_DIR is unset; without one, Sophia serves its API and MCP only.
Ctrl-C stops it after a final flush.
";

const CELL_HELP: &str = "\
gardend cell

Runs the engine as a hosted cell: one profile, no link printed, configured
only by environment variables (container images, a gateway, and sophia-mcp's
local backend start it this way). Plain `gardend` with no verb does the same.

  GARDEN_PROFILE_DIR     the profile directory (without it, a fresh temporary
                         directory: nothing is kept)
  GARDEN_LOOPBACK_HOST   bind host (default 127.0.0.1)
  GARDEN_LOOPBACK_PORT   bind port (default 0: any free port)
  GARDEN_LOOPBACK_TOKEN  bearer token (default: random per run)
  GARDEN_DURABLE_DIR     durable snapshot directory (hydrate and flush)

<profile>/loopback.json names the running cell (port, token, pid, version);
a clean stop (SIGTERM, Ctrl-C, idle) removes it, a crash leaves it.
";

const HOME_HELP: &str = "\
gardend home [--profile <dir>] [--json]

Prints the profile directory (the Sophia home) the verbs use and the rule that
chose it; --json prints {\"home\", \"reason\", \"rule\"} as `sophia home --json`
does. Reads only: creates nothing. The order:

  flag                           --profile <dir> (or --profile-dir)
  env:SOPHIA_HOME                SOPHIA_HOME
  env:SOPHIA_MCP_PROFILE_DIR     SOPHIA_MCP_PROFILE_DIR (legacy)
  env:GARDEN_PROFILE_DIR         GARDEN_PROFILE_DIR (legacy)
  existing:~/sophia              ~/sophia, if it exists
  existing:app-data              the OS application-data profile, if it exists
  existing:~/.sophia-mcp/profile ~/.sophia-mcp/profile, if it exists
  default:~/sophia               otherwise ~/sophia

A hosted cell (no verb, `gardend cell`) reads GARDEN_PROFILE_DIR only.
";

const USAGE: &str =
    "usage: gardend serve|cell|home|url|token|service|chat|visitors|load|index|help ... \
| --version [--json] | --check-update | update  (gardend --help)";

const VISITORS_HELP: &str = "\
gardend visitors status [--profile <dir>]
gardend visitors off | on [--profile <dir>]
gardend visitors list [--profile <dir>]
gardend visitors ban | unban <account> [--profile <dir>]

A public Sophia (public.json) may open one folder of a public graph to people
signed in with a Sophia account (`visitorFolders`). There each account makes
documents and edits only its own.

  off     no visitor writes anywhere, from the next request or room frame on
          (the file <profile>/public/visitor-writes.off; `on` removes it).
          Reading goes on. gardend also turns it off itself when more new
          documents arrive in an hour than newDocumentsPerHour allows.
  list    the accounts that have written (acct-…, their name, first seen)
          and how many documents each has.
  ban     an account (acct-… as `list` shows it, or cognito:<sub>) writes
          no more; its documents stay until you trash or delete them.
A running gardend needs no restart for any of these.
";

const URL_HELP: &str = "\
gardend url [--profile <dir>] [--port <n>]

Prints the open link for a profile: the running gardend's port and key when
one serves the profile, else the port it would use and the profile's key.
";

const TOKEN_HELP: &str = "\
gardend token create --label <name> [--grant <grant>] [--graph <id>]...
                     [--expires <90s|10m|12h|30d> | --expires-days <n>]
                     [--profile <dir>] [--json]
gardend token list [--profile <dir>] [--json]
gardend token revoke <id> [--profile <dir>]

Client tokens for one profile, sent as \"Authorization: Bearer <token>\" to the
REST API and /mcp. `create` prints the secret once; the profile keeps only its
hash. --profile <dir> is the profile directory, as in every verb (--profile-dir
works too); `--profile <grant>` still names a grant, deprecated. Grants (--grant):
  read-only    read graphs, documents, search, RDF queries (the default)
  authoring    read and write documents, workspace, artifacts, wires
  member       every read, authoring's writes and MCP tools; no deletes, graph
               creation, imports or restores, RDF loads or updates. For agents:
               the grant Cloudflare Access members get
  rdf-admin    query, load, update and dump RDF
  grapevine    a chat bridge on named graphs (needs --graph): list and open
               them, query their RDF, update only its own lanes (never
               :user:rdf), run their Operations
  grapevine-sessions
               grapevine, and drive the owner's agent sessions on those
               graphs (people in a chat room may ask the owner's agents to
               act with the owner's authority); no other part of Compute
  session-all  every scope, like the master key
On /mcp every grant may call the tools whose own scopes it holds, and
tools/list shows a read-only, authoring or rdf-admin token only those.
--graph (repeatable, or a comma list) limits the token to those graphs: any
other is 403, and list_graphs and /me/capabilities show only them. Without it
the token reaches every graph its grant does. --expires takes a duration,
--expires-days days: 1 second to 365 days (default 30 days); an expired token
is 401 with \"expired\" in the body. `revoke` takes the id or the first
characters `list` shows. A running gardend needs no restart: it reads the
token store on every request.
";

const SERVICE_HELP: &str = "\
gardend service install [--profile <dir>] [--port <n>] [--print]
gardend service uninstall
gardend service status
gardend service status <id> [--profile <dir>]
gardend service env set <NAME> [--service <id>] [--profile <dir>]
gardend service env unset <NAME> [--service <id>] [--profile <dir>]
gardend service env list [--service <id>] [--profile <dir>]
gardend service enable <id> [--grant <grant> --graph <id>... | --no-grant] [--profile <dir>]
gardend service disable <id> [--profile <dir>]

install writes and starts a user service running
`gardend serve --profile <dir> --port <n>` at login:
  macOS  ~/Library/LaunchAgents/dev.sophia.gardend.plist,
         logs in ~/Library/Logs/Sophia/gardend.log
  Linux  ~/.config/systemd/user/gardend.service,
         logs in the journal: journalctl --user -u gardend -f
It copies GARDEN_UI_DIR, GARDEN_SERVICES_DIR, GARDEN_CHOREOGRAPH_*,
GARDEN_CF_ACCESS_*, GARDEN_ALLOWED_ORIGINS, GARDEN_PUBLIC_BASE_URL,
GARDEN_LOOPBACK_HOST, GARDEN_NO_UPDATE_CHECK, RUST_LOG and PATH from your
shell into the service.
--print shows the file and changes nothing. uninstall stops and removes the
service and keeps the profile. Linux needs systemd running (on WSL2:
`[boot]` `systemd=true` in /etc/wsl.conf); without it, run `gardend serve`.
Windows: not yet; run `gardend serve` yourself.

env: settings for the local services gardend supervises (Choreograph, and
any services/<id>/ beside gardend or in GARDEN_SERVICES_DIR), such as model
keys a shipped service.json cannot hold. The value is read from standard
input (`gardend service env set ANTHROPIC_API_KEY < key.txt`, or paste it
when asked), never from the command line. Without --service it reaches every
service (<profile>/services.env); with --service <id>, that one
(<profile>/services/<id>.env, over the shared one). Owner-only. When a
gardend serves the profile, the running services it reaches restart to use
it. list shows names, never values.

enable / disable: whether gardend starts a local service when it boots, for
this profile (<profile>/services/<id>.autostart, over the service's own
default). Chat (`vehicle`) starts by default; Sophia Compute
(`choreograph`, workflows) does not:

  gardend service enable choreograph

When a gardend serves the profile, enable starts the service now and disable
stops it. GARDEN_<ID>_AUTOSTART=0 in gardend's environment keeps a service
off whatever the profile says. A workflow run through gardend's MCP
(`workflow_run_start`) still starts Sophia Compute when it is needed.

--grant: a service's own token holds the member grant. A service whose
service.json requests a narrow named grant (`\"requestsGrant\": \"grapevine\"`)
holds it, in place of member and limited to the graphs you name, only once
you consent here; the manifest alone never gives it:

  gardend service enable grapevine --grant grapevine --graph notes

The consent stays until you withdraw it (<profile>/services/<id>.grant.json):
enable without --grant leaves it as it stands; `enable <id> --no-grant` and
disable withdraw it. A grant the service's manifest does not request is
refused.

status <id>: what the supervisor says of one service. A service that needs
the owner exits with code 78 after writing one line `needs-owner: <reason>`
(stdout or stderr); gardend does not restart it, nor start it at boot, and
status shows the reason (<profile>/services/<id>.needs-owner) until enable,
or a start, starts it again.
";

const CHAT_HELP: &str = "\
gardend chat key set [--profile <dir>]
gardend chat key clear [--profile <dir>]

Chat (services/vehicle/ next to gardend) and Sophia Compute
(services/choreograph/, workflows) are local services gardend starts and
supervises. Their models come through OpenRouter, with your own key:

  gardend chat key set < key.txt      or paste it when asked

keeps it in <profile>/services.env (owner-only) and gives it to every local
service as OPENROUTER_API_KEY (`gardend service env set OPENROUTER_API_KEY`).
When a gardend serves the profile, chat restarts at once to use it. clear
removes it.
";

const LOAD_HELP: &str = "\
gardend load --graph <id> [--profile <dir>] [--format nt|nq|ttl|trig]
             [--into <graph-iri>] [--threads <n>] [--max-memory-mb <n>] <file|->

Streams an RDF file into one graph through Oxigraph's bulk loader: a
statistical cube of tens of millions of quads, which the HTTP import (one
transaction, in memory, at most 500 MiB) cannot take. The file is read as a
stream; a name ending in .gz is decompressed on the way. The format comes from
the name (.nt, .nq, .ttl, .trig) or --format; standard input (-) needs
--format.

  N-Triples, Turtle    into the graph's user:rdf named graph, or --into <iri>
  N-Quads, TriG        each quad into its own named graph; default-graph quads
                       into user:rdf (or --into). A quad naming one of the
                       graph's reserved projection graphs refuses the load.

The load is atomic: it commits once at the end, and a parse error or a refused
graph loads nothing. Run it while no gardend serves the profile (it refuses
otherwise: the store takes one process, and nobody reads a half-loaded graph);
create the graph first (create_graph, or the app). Loading the same file again
adds nothing (RDF quads are a set). Progress goes to standard error, then a
count of quads per named graph.
";

const INDEX_HELP: &str = "\
gardend index --graph <id> [--profile <dir>] [--langs es,en] [--model <id>]
              [--documents] [--threads <n>] [--off]

Turns on `find` for one graph: every entity of the graph's own RDF (datasets,
code lists, classes and properties, people, places; never Data Cube
observations) becomes one short sentence, embedded with a multilingual model
(intfloat/multilingual-e5-small, downloaded once), and `find` searches them by
meaning and by words together. The index lives in the graph's
indexes/entities/ and travels with the graph folder.

  --langs <a,b>   label and description preference (default en,es)
  --model <id>    intfloat/multilingual-e5-small (default) or
                  intfloat/multilingual-e5-base (better top hit, ~3x slower)
  --documents     also index the graph's documents (title and opening)
  --threads <n>   embedding threads (default GARDEN_EMBED_THREADS, else up to 4)
  --off           turn find off (the index files stay)

With no gardend serving the profile, the index is built here; with one, that
gardend builds it (a semantic refresh job) and this command follows the job.
Only changed entities are embedded again. After `gardend load` into a graph
with find on, the index refreshes by itself (--no-index skips that). Embedding
is the slow part: about 20 entities a second per 4 laptop threads.
";

/// Flags and positionals of one verb.
#[derive(Debug, Default)]
struct Parsed {
    values: BTreeMap<String, String>,
    switches: BTreeSet<String>,
    positionals: Vec<String>,
    help: bool,
}

impl Parsed {
    fn value(&self, name: &str) -> Option<String> {
        self.values.get(name).cloned()
    }
}

fn split(
    args: &[String],
    valued: &[&str],
    switches: &[&str],
    usage: &str,
) -> Result<Parsed, String> {
    let mut parsed = Parsed::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "-h" || arg == "--help" {
            parsed.help = true;
            continue;
        }
        if !arg.starts_with("--") {
            parsed.positionals.push(arg.clone());
            continue;
        }
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (arg.as_str(), None),
        };
        if valued.contains(&name) {
            let value = match inline {
                Some(value) => value,
                None => iter
                    .next()
                    .cloned()
                    .ok_or_else(|| format!("{name} needs a value\n\n{usage}"))?,
            };
            parsed.values.insert(name.to_string(), value);
        } else if switches.contains(&name) && inline.is_none() {
            parsed.switches.insert(name.to_string());
        } else {
            return Err(format!("unknown option {arg}\n\n{usage}"));
        }
    }
    Ok(parsed)
}

fn no_positionals(parsed: &Parsed, usage: &str) -> Result<(), String> {
    match parsed.positionals.first() {
        Some(extra) => Err(format!("unexpected argument {extra:?}\n\n{usage}")),
        None => Ok(()),
    }
}

fn port(parsed: &Parsed, usage: &str) -> Result<Option<u16>, String> {
    parsed
        .value("--port")
        .map(|value| {
            value
                .parse::<u16>()
                .map_err(|error| format!("--port {value:?}: {error}\n\n{usage}"))
        })
        .transpose()
}

/// `--profile` or `--profile-dir`, not both.
fn profile_dir_flag(parsed: &Parsed, usage: &str) -> Result<Option<String>, String> {
    match (parsed.value("--profile"), parsed.value("--profile-dir")) {
        (Some(_), Some(_)) => Err(format!(
            "give --profile or --profile-dir, not both\n\n{usage}"
        )),
        (one, other) => Ok(one.or(other)),
    }
}

fn serve_args(rest: &[String], usage: &str) -> Result<Result<ServeArgs, ()>, String> {
    let parsed = split(rest, &["--profile", "--profile-dir", "--port"], &[], usage)?;
    if parsed.help {
        return Ok(Err(()));
    }
    no_positionals(&parsed, usage)?;
    Ok(Ok(ServeArgs {
        profile: profile_dir_flag(&parsed, usage)?,
        port: port(&parsed, usage)?,
    }))
}

/// `Ok(None)`: not a self-host verb (gardend carries on as before).
/// `Err`: a self-host verb used wrongly; the text includes its usage.
pub fn parse(args: &[String]) -> Result<Option<Command>, String> {
    let Some(verb) = args.first().map(String::as_str) else {
        return Ok(None);
    };
    let rest = &args[1..];
    let help = |topic: &str| -> Result<Option<Command>, String> {
        Ok(Some(Command::Help(Some(topic.to_string()))))
    };
    match verb {
        "help" | "--help" | "-h" => Ok(Some(Command::Help(rest.first().cloned()))),
        "serve" => match serve_args(rest, SERVE_HELP)? {
            Ok(args) => Ok(Some(Command::Serve(args))),
            Err(()) => help("serve"),
        },
        "url" => match serve_args(rest, URL_HELP)? {
            Ok(args) => Ok(Some(Command::Url(args))),
            Err(()) => help("url"),
        },
        "cell" => {
            let parsed = split(rest, &[], &[], CELL_HELP)?;
            if parsed.help {
                return help("cell");
            }
            no_positionals(&parsed, CELL_HELP)?;
            Ok(Some(Command::Cell))
        }
        "home" => {
            let parsed = split(
                rest,
                &["--profile", "--profile-dir"],
                &["--json"],
                HOME_HELP,
            )?;
            if parsed.help {
                return help("home");
            }
            no_positionals(&parsed, HOME_HELP)?;
            Ok(Some(Command::Home {
                profile_dir: profile_dir_flag(&parsed, HOME_HELP)?,
                json: parsed.switches.contains("--json"),
            }))
        }
        "token" => parse_token(rest),
        "service" => parse_service(rest),
        "chat" => parse_chat(rest),
        "load" => parse_load(rest),
        "index" => parse_index(rest),
        "visitors" => parse_visitors(rest),
        // The older commands, handled in gardend's main.
        _ if verb == "update" || args.iter().any(|a| is_version_or_check_update(a)) => Ok(None),
        other => Err(format!("unknown command {other:?}\n{USAGE}")),
    }
}

fn is_version_or_check_update(arg: &str) -> bool {
    matches!(arg, "--version" | "-V" | "--check-update")
}

/// `token create`'s directory and, deprecated, its grant: `--profile` used to
/// name the grant. A grant id there keeps that meaning (with a note on
/// stderr); anything else is the directory, as in every other verb.
fn token_profile(parsed: &Parsed) -> Result<(Option<String>, Option<String>), String> {
    match parsed.value("--profile") {
        Some(grant) if GRANT_PROFILES.contains(&grant.as_str()) => {
            eprintln!(
                "gardend: `token create --profile {grant}` is deprecated: use --grant {grant} \
                 (--profile is the profile directory)"
            );
            Ok((parsed.value("--profile-dir"), Some(grant)))
        }
        _ => Ok((profile_dir_flag(parsed, TOKEN_HELP)?, None)),
    }
}

fn parse_token(rest: &[String]) -> Result<Option<Command>, String> {
    let help: Result<Option<Command>, String> = Ok(Some(Command::Help(Some("token".to_string()))));
    let Some(action) = rest.first().map(String::as_str) else {
        return Err(format!("which token action?\n\n{TOKEN_HELP}"));
    };
    let rest = &rest[1..];
    match action {
        "-h" | "--help" | "help" => help,
        "create" => {
            // `--graph` repeats (or takes a comma list): taken out before the
            // single-valued flags are split.
            let mut graphs = Vec::new();
            let mut others = Vec::new();
            let mut words = rest.iter();
            while let Some(word) = words.next() {
                let value = match word.split_once('=') {
                    Some(("--graph", value)) => Some(value.to_string()),
                    _ if word == "--graph" => Some(
                        words
                            .next()
                            .cloned()
                            .ok_or_else(|| format!("--graph needs a value\n\n{TOKEN_HELP}"))?,
                    ),
                    _ => None,
                };
                match value {
                    Some(value) => graphs.extend(
                        value
                            .split(',')
                            .map(str::trim)
                            .filter(|graph| !graph.is_empty())
                            .map(str::to_string),
                    ),
                    None => others.push(word.clone()),
                }
            }
            let rest = others.as_slice();
            let parsed = split(
                rest,
                &[
                    "--label",
                    "--profile",
                    "--grant",
                    "--expires-days",
                    "--expires",
                    "--profile-dir",
                ],
                &["--json"],
                TOKEN_HELP,
            )?;
            if parsed.help {
                return help;
            }
            no_positionals(&parsed, TOKEN_HELP)?;
            let label = parsed
                .value("--label")
                .map(|label| label.trim().to_string())
                .filter(|label| !label.is_empty())
                .ok_or_else(|| {
                    format!("token create needs --label <name>, so you can tell tokens apart\n\n{TOKEN_HELP}")
                })?;
            let (profile_dir, legacy_grant) = token_profile(&parsed)?;
            let grant = match (legacy_grant, parsed.value("--grant")) {
                (Some(_), Some(_)) => {
                    return Err(format!(
                        "give --grant or --profile <grant>, not both\n\n{TOKEN_HELP}"
                    ))
                }
                (one, other) => one.or(other).unwrap_or_else(|| "read-only".to_string()),
            };
            if !GRANT_PROFILES.contains(&grant.as_str()) {
                return Err(format!(
                    "unknown grant {grant:?}: choose one of {}\n\n{TOKEN_HELP}",
                    GRANT_PROFILES.join(", ")
                ));
            }
            let expires_days = parsed
                .value("--expires-days")
                .map(|value| {
                    value.parse::<u32>().map_err(|error| {
                        format!("--expires-days {value:?}: {error}\n\n{TOKEN_HELP}")
                    })
                })
                .transpose()?;
            let expires_seconds = parsed
                .value("--expires")
                .map(|value| super::tokens::parse_duration_seconds(&value))
                .transpose()
                .map_err(|error| format!("{error}\n\n{TOKEN_HELP}"))?;
            if expires_seconds.is_some() && expires_days.is_some() {
                return Err(format!(
                    "give --expires or --expires-days, not both\n\n{TOKEN_HELP}"
                ));
            }
            Ok(Some(Command::TokenCreate(TokenCreateArgs {
                label,
                grant,
                expires_days,
                expires_seconds,
                graphs,
                profile_dir,
                json: parsed.switches.contains("--json"),
            })))
        }
        "list" => {
            let parsed = split(
                rest,
                &["--profile", "--profile-dir"],
                &["--json"],
                TOKEN_HELP,
            )?;
            if parsed.help {
                return help;
            }
            no_positionals(&parsed, TOKEN_HELP)?;
            Ok(Some(Command::TokenList {
                profile_dir: profile_dir_flag(&parsed, TOKEN_HELP)?,
                json: parsed.switches.contains("--json"),
            }))
        }
        "revoke" => {
            let parsed = split(rest, &["--profile", "--profile-dir"], &[], TOKEN_HELP)?;
            if parsed.help {
                return help;
            }
            let [id] = parsed.positionals.as_slice() else {
                return Err(format!("token revoke takes one token id\n\n{TOKEN_HELP}"));
            };
            Ok(Some(Command::TokenRevoke {
                id: id.clone(),
                profile_dir: profile_dir_flag(&parsed, TOKEN_HELP)?,
            }))
        }
        other => Err(format!("unknown token action {other:?}\n\n{TOKEN_HELP}")),
    }
}

fn parse_service(rest: &[String]) -> Result<Option<Command>, String> {
    let help: Result<Option<Command>, String> =
        Ok(Some(Command::Help(Some("service".to_string()))));
    let Some(action) = rest.first().map(String::as_str) else {
        return Err(format!("which service action?\n\n{SERVICE_HELP}"));
    };
    let rest = &rest[1..];
    match action {
        "-h" | "--help" | "help" => help,
        "install" => {
            let parsed = split(
                rest,
                &["--profile", "--profile-dir", "--port"],
                &["--print"],
                SERVICE_HELP,
            )?;
            if parsed.help {
                return help;
            }
            no_positionals(&parsed, SERVICE_HELP)?;
            Ok(Some(Command::ServiceInstall(ServiceArgs {
                profile: profile_dir_flag(&parsed, SERVICE_HELP)?,
                port: port(&parsed, SERVICE_HELP)?,
                print: parsed.switches.contains("--print"),
            })))
        }
        "env" => {
            let Some(env_action) = rest.first().map(String::as_str) else {
                return Err(format!("service env set, unset or list?\n\n{SERVICE_HELP}"));
            };
            let parsed = split(
                &rest[1..],
                &["--service", "--profile", "--profile-dir"],
                &[],
                SERVICE_HELP,
            )?;
            if parsed.help {
                return help;
            }
            let service = parsed.value("--service");
            let profile_dir = profile_dir_flag(&parsed, SERVICE_HELP)?;
            match env_action {
                "set" | "unset" => {
                    let [name] = parsed.positionals.as_slice() else {
                        return Err(format!(
                            "service env {env_action} takes one variable name (the value comes from standard input)\n\n{SERVICE_HELP}"
                        ));
                    };
                    let name = name.clone();
                    Ok(Some(if env_action == "set" {
                        Command::ServiceEnvSet {
                            name,
                            service,
                            profile_dir,
                        }
                    } else {
                        Command::ServiceEnvUnset {
                            name,
                            service,
                            profile_dir,
                        }
                    }))
                }
                "list" => {
                    no_positionals(&parsed, SERVICE_HELP)?;
                    Ok(Some(Command::ServiceEnvList {
                        service,
                        profile_dir,
                    }))
                }
                other => Err(format!(
                    "unknown service env action {other:?}\n\n{SERVICE_HELP}"
                )),
            }
        }
        "enable" | "disable" => {
            // `--graph` repeats (or takes a comma list), as for tokens.
            let mut graphs = Vec::new();
            let mut others = Vec::new();
            let mut words = rest.iter();
            while let Some(word) = words.next() {
                let value = match word.split_once('=') {
                    Some(("--graph", value)) => Some(value.to_string()),
                    _ if word == "--graph" => Some(
                        words
                            .next()
                            .cloned()
                            .ok_or_else(|| format!("--graph needs a value\n\n{SERVICE_HELP}"))?,
                    ),
                    _ => None,
                };
                match value {
                    Some(value) => graphs.extend(
                        value
                            .split(',')
                            .map(str::trim)
                            .filter(|graph| !graph.is_empty())
                            .map(str::to_string),
                    ),
                    None => others.push(word.clone()),
                }
            }
            let rest = others.as_slice();
            let parsed = split(
                rest,
                &["--profile", "--profile-dir", "--grant"],
                &["--no-grant"],
                SERVICE_HELP,
            )?;
            let withdraw = parsed.switches.contains("--no-grant");
            if withdraw && (action == "disable" || parsed.value("--grant").is_some()) {
                return Err(format!(
                    "--no-grant goes with enable alone (disable withdraws a grant already)\n\n{SERVICE_HELP}"
                ));
            }
            if parsed.help {
                return help;
            }
            let [service] = parsed.positionals.as_slice() else {
                return Err(format!(
                    "service {action} takes one service id (choreograph, vehicle, ...)\n\n{SERVICE_HELP}"
                ));
            };
            let grant = match parsed.value("--grant") {
                None if graphs.is_empty() => None,
                None => {
                    return Err(format!(
                        "--graph names the graphs of a grant: give --grant <grant> too\n\n{SERVICE_HELP}"
                    ))
                }
                Some(_) if action == "disable" => {
                    return Err(format!(
                        "disable withdraws a service's grant; it takes no --grant\n\n{SERVICE_HELP}"
                    ))
                }
                Some(grant) => {
                    if !crate::loopback_token_grants::grant_requires_graph_list(&grant) {
                        return Err(format!(
                            "a service may be given only a graph-limited grant (grapevine, grapevine-sessions, compute), not {grant:?}\n\n{SERVICE_HELP}"
                        ));
                    }
                    if graphs.is_empty() {
                        return Err(format!(
                            "the {grant} grant is given only for named graphs: add --graph <id>\n\n{SERVICE_HELP}"
                        ));
                    }
                    graphs.sort();
                    graphs.dedup();
                    Some(crate::local_service_host::ServiceGrant { grant, graphs })
                }
            };
            Ok(Some(Command::ServiceEnable {
                service: service.clone(),
                enabled: action == "enable",
                grant,
                withdraw,
                profile_dir: profile_dir_flag(&parsed, SERVICE_HELP)?,
            }))
        }
        "status" if rest.first().is_some_and(|word| !word.starts_with('-')) => {
            let parsed = split(rest, &["--profile", "--profile-dir"], &[], SERVICE_HELP)?;
            if parsed.help {
                return help;
            }
            let [service] = parsed.positionals.as_slice() else {
                return Err(format!(
                    "service status takes at most one service id\n\n{SERVICE_HELP}"
                ));
            };
            Ok(Some(Command::ServiceStatusOf {
                service: service.clone(),
                profile_dir: profile_dir_flag(&parsed, SERVICE_HELP)?,
            }))
        }
        "uninstall" | "status" => {
            let parsed = split(rest, &[], &[], SERVICE_HELP)?;
            if parsed.help {
                return help;
            }
            no_positionals(&parsed, SERVICE_HELP)?;
            Ok(Some(if action == "status" {
                Command::ServiceStatus
            } else {
                Command::ServiceUninstall
            }))
        }
        other => Err(format!(
            "unknown service action {other:?}\n\n{SERVICE_HELP}"
        )),
    }
}

fn parse_chat(rest: &[String]) -> Result<Option<Command>, String> {
    let help: Result<Option<Command>, String> = Ok(Some(Command::Help(Some("chat".to_string()))));
    match rest.first().map(String::as_str) {
        None => Err(format!("which chat action?\n\n{CHAT_HELP}")),
        Some("-h" | "--help" | "help") => help,
        Some("key") => {
            let Some(action) = rest.get(1).map(String::as_str) else {
                return Err(format!("chat key set or chat key clear?\n\n{CHAT_HELP}"));
            };
            let parsed = split(&rest[2..], &["--profile", "--profile-dir"], &[], CHAT_HELP)?;
            if parsed.help || matches!(action, "-h" | "--help") {
                return help;
            }
            no_positionals(&parsed, CHAT_HELP)?;
            let profile_dir = profile_dir_flag(&parsed, CHAT_HELP)?;
            match action {
                "set" => Ok(Some(Command::ChatKeySet { profile_dir })),
                "clear" => Ok(Some(Command::ChatKeyClear { profile_dir })),
                other => Err(format!("unknown chat key action {other:?}\n\n{CHAT_HELP}")),
            }
        }
        Some(other) => Err(format!("unknown chat action {other:?}\n\n{CHAT_HELP}")),
    }
}

fn parse_visitors(rest: &[String]) -> Result<Option<Command>, String> {
    let help: Result<Option<Command>, String> =
        Ok(Some(Command::Help(Some("visitors".to_string()))));
    let Some(action) = rest.first().map(String::as_str) else {
        return Err(format!("which visitors action?\n\n{VISITORS_HELP}"));
    };
    if matches!(action, "-h" | "--help" | "help") {
        return help;
    }
    let parsed = split(
        &rest[1..],
        &["--profile", "--profile-dir"],
        &[],
        VISITORS_HELP,
    )?;
    if parsed.help {
        return help;
    }
    let profile_dir = profile_dir_flag(&parsed, VISITORS_HELP)?;
    let account = || -> Result<String, String> {
        match parsed.positionals.as_slice() {
            [one] => Ok(one.clone()),
            _ => Err(format!(
                "name one account (acct-… or cognito:<sub>)\n\n{VISITORS_HELP}"
            )),
        }
    };
    let action = match action {
        "status" | "off" | "on" | "list" => {
            no_positionals(&parsed, VISITORS_HELP)?;
            match action {
                "status" => VisitorsAction::Status,
                "off" => VisitorsAction::Off,
                "on" => VisitorsAction::On,
                _ => VisitorsAction::List,
            }
        }
        "ban" => VisitorsAction::Ban(account()?),
        "unban" => VisitorsAction::Unban(account()?),
        other => {
            return Err(format!(
                "unknown visitors action {other:?}\n\n{VISITORS_HELP}"
            ))
        }
    };
    Ok(Some(Command::Visitors {
        action,
        profile_dir,
    }))
}

fn parse_load(rest: &[String]) -> Result<Option<Command>, String> {
    let parsed = split(
        rest,
        &[
            "--graph",
            "--profile",
            "--profile-dir",
            "--format",
            "--into",
            "--threads",
            "--max-memory-mb",
        ],
        &["--no-index"],
        LOAD_HELP,
    )?;
    if parsed.help {
        return Ok(Some(Command::Help(Some("load".to_string()))));
    }
    let graph = parsed
        .value("--graph")
        .ok_or_else(|| format!("gardend load needs --graph <id>\n\n{LOAD_HELP}"))?;
    let [input] = parsed.positionals.as_slice() else {
        return Err(format!(
            "gardend load takes one file (or - for standard input)\n\n{LOAD_HELP}"
        ));
    };
    let number = |name: &str| -> Result<Option<usize>, String> {
        parsed
            .value(name)
            .map(|value| {
                value
                    .parse::<usize>()
                    .map_err(|error| format!("{name} {value:?}: {error}\n\n{LOAD_HELP}"))
            })
            .transpose()
    };
    Ok(Some(Command::Load(LoadArgs {
        profile: profile_dir_flag(&parsed, LOAD_HELP)?,
        graph,
        format: parsed.value("--format"),
        into: parsed.value("--into"),
        input: input.clone(),
        threads: number("--threads")?,
        max_memory_mb: number("--max-memory-mb")?,
        no_index: parsed.switches.contains("--no-index"),
    })))
}

fn parse_index(rest: &[String]) -> Result<Option<Command>, String> {
    let parsed = split(
        rest,
        &[
            "--graph",
            "--profile",
            "--profile-dir",
            "--langs",
            "--model",
            "--threads",
        ],
        &["--off", "--documents"],
        INDEX_HELP,
    )?;
    if parsed.help {
        return Ok(Some(Command::Help(Some("index".to_string()))));
    }
    let graph = parsed
        .value("--graph")
        .ok_or_else(|| format!("gardend index needs --graph <id>\n\n{INDEX_HELP}"))?;
    if !parsed.positionals.is_empty() {
        return Err(format!("gardend index takes no file\n\n{INDEX_HELP}"));
    }
    let threads = parsed
        .value("--threads")
        .map(|value| {
            value
                .parse::<usize>()
                .map_err(|error| format!("--threads {value:?}: {error}"))
        })
        .transpose()?;
    Ok(Some(Command::Index(IndexArgs {
        profile: profile_dir_flag(&parsed, INDEX_HELP)?,
        graph,
        off: parsed.switches.contains("--off"),
        langs: parsed.value("--langs").map(|value| {
            value
                .split(',')
                .map(|lang| lang.trim().to_string())
                .filter(|lang| !lang.is_empty())
                .collect()
        }),
        model: parsed.value("--model"),
        documents: parsed.switches.contains("--documents"),
        threads,
    })))
}

pub(crate) fn help_text(topic: Option<&str>) -> &'static str {
    match topic {
        Some("serve") => SERVE_HELP,
        Some("cell") => CELL_HELP,
        Some("home") => HOME_HELP,
        Some("url") => URL_HELP,
        Some("token") => TOKEN_HELP,
        Some("service") => SERVICE_HELP,
        Some("chat") => CHAT_HELP,
        Some("load") => LOAD_HELP,
        Some("index") => INDEX_HELP,
        Some("visitors") => VISITORS_HELP,
        _ => HELP,
    }
}

/// Run every verb except `serve` and `cell` (which boot the engine in gardend's own
/// `main`). Returns the process exit code.
pub fn run(command: Command) -> i32 {
    let env: Env = &process_env;
    let os = std::env::consts::OS;
    let outcome: Result<(String, i32), String> = match command {
        Command::Help(topic) => Ok((help_text(topic.as_deref()).to_string(), 0)),
        Command::Serve(_) => Err("serve boots the engine from gardend's main".to_string()),
        Command::Cell => Err("cell boots the engine from gardend's main".to_string()),
        Command::Home { profile_dir, json } => {
            resolve_home(profile_dir.as_deref(), os, env).map(|resolved| {
                let text = if json {
                    // Key order and bytes as `sophia home --json` prints them.
                    let out = serde_json::json!({
                        "home": resolved.dir.display().to_string(),
                        "reason": resolved.rule.describe(),
                        "rule": resolved.rule.id(),
                    });
                    format!("{out}\n")
                } else {
                    format!(
                        "{}\n  chosen because: {}\n",
                        resolved.dir.display(),
                        resolved.rule.describe()
                    )
                };
                (text, 0)
            })
        }
        Command::Load(args) => resolve_profile_dir(args.profile.as_deref(), os, env)
            .and_then(|dir| load::load(&dir, &args))
            .map(|text| (text, 0)),
        Command::Index(args) => resolve_profile_dir(args.profile.as_deref(), os, env)
            .and_then(|dir| index::index(&dir, &args))
            .map(|text| (text, 0)),
        Command::Url(args) => url(&args, os, env).map(|text| (text, 0)),
        Command::TokenCreate(args) => resolve_profile_dir(args.profile_dir.as_deref(), os, env)
            .and_then(|dir| tokens::create(&dir, &args))
            .map(|text| (text, 0)),
        Command::TokenList { profile_dir, json } => {
            resolve_profile_dir(profile_dir.as_deref(), os, env)
                .and_then(|dir| tokens::list(&dir, json))
                .map(|text| (text, 0))
        }
        Command::TokenRevoke { id, profile_dir } => {
            resolve_profile_dir(profile_dir.as_deref(), os, env)
                .and_then(|dir| tokens::revoke(&dir, &id))
                .map(|text| (text, 0))
        }
        Command::ServiceInstall(args) => service::install(&args, env).map(|text| (text, 0)),
        Command::ServiceUninstall => service::uninstall(env).map(|text| (text, 0)),
        Command::ServiceStatus => {
            service::status(env).map(|(text, running)| (text, if running { 0 } else { 3 }))
        }
        Command::ServiceStatusOf {
            service,
            profile_dir,
        } => resolve_profile_dir(profile_dir.as_deref(), os, env)
            .and_then(|dir| chat::service_status(&dir, &service))
            .map(|text| (text, 0)),
        Command::ChatKeySet { profile_dir } => resolve_profile_dir(profile_dir.as_deref(), os, env)
            .and_then(|dir| {
                chat::read_value_from_stdin(
                    "Paste your OpenRouter API key (it starts with sk-or-), then press Enter: ",
                )
                .and_then(|key| chat::set_key(&dir, &key))
            })
            .map(|text| (text, 0)),
        Command::ServiceEnvSet {
            name,
            service,
            profile_dir,
        } => chat::Scope::from_flag(service.as_deref())
            .and_then(|scope| {
                let dir = resolve_profile_dir(profile_dir.as_deref(), os, env)?;
                let value = chat::read_value_from_stdin(&format!("Value of {name}, then Enter: "))?;
                chat::set_value(&dir, &scope, &name, &value)
            })
            .map(|text| (text, 0)),
        Command::ServiceEnvUnset {
            name,
            service,
            profile_dir,
        } => chat::Scope::from_flag(service.as_deref())
            .and_then(|scope| {
                let dir = resolve_profile_dir(profile_dir.as_deref(), os, env)?;
                chat::unset_value(&dir, &scope, &name)
            })
            .map(|text| (text, 0)),
        Command::ServiceEnvList {
            service,
            profile_dir,
        } => chat::Scope::from_flag(service.as_deref())
            .and_then(|scope| {
                let dir = resolve_profile_dir(profile_dir.as_deref(), os, env)?;
                chat::list_names(&dir, service.as_ref().map(|_| &scope))
            })
            .map(|text| (text, 0)),
        Command::ServiceEnable {
            service,
            enabled,
            grant,
            withdraw,
            profile_dir,
        } => resolve_profile_dir(profile_dir.as_deref(), os, env)
            .and_then(|dir| {
                let consent = match (&grant, enabled, withdraw) {
                    (Some(grant), _, _) => chat::Consent::Give(grant),
                    (None, false, _) | (None, true, true) => chat::Consent::Withdraw,
                    (None, true, false) => chat::Consent::Keep,
                };
                chat::set_enabled(&dir, &service, enabled, consent)
            })
            .map(|text| (text, 0)),
        Command::Visitors {
            action,
            profile_dir,
        } => resolve_profile_dir(profile_dir.as_deref(), os, env)
            .and_then(|dir| super::visitors::run(&dir, &action))
            .map(|text| (text, 0)),
        Command::ChatKeyClear { profile_dir } => {
            resolve_profile_dir(profile_dir.as_deref(), os, env)
                .and_then(|dir| chat::clear_key(&dir))
                .map(|text| (text, 0))
        }
    };
    match outcome {
        Ok((text, code)) => {
            print!("{text}");
            code
        }
        Err(error) => {
            eprintln!("gardend: {error}");
            if error.contains("not available on Windows") {
                2
            } else {
                1
            }
        }
    }
}

/// `gardend url`: the link of the gardend serving the profile, else the
/// link `gardend serve` will print for it.
fn url(args: &ServeArgs, os: &str, env: Env) -> Result<String, String> {
    let profile_dir = resolve_profile_dir(args.profile.as_deref(), os, env)?;
    if let Some(running) = serving_now(&profile_dir) {
        if !running.token.is_empty() {
            return Ok(format!(
                "{}\n",
                open_url("127.0.0.1", running.port, &running.token)
            ));
        }
    }
    ensure_profile_dir(&profile_dir)?;
    let (key, _) = ensure_profile_key(&profile_dir)?;
    let port = resolve_port(args.port, env)?;
    eprintln!(
        "(no gardend is serving {} right now; start it with `gardend serve`)",
        profile_dir.display()
    );
    Ok(format!("{}\n", open_url("127.0.0.1", port, &key)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn plain_gardend_and_old_commands_are_not_self_host_verbs() {
        assert_eq!(parse(&argv(&[])).unwrap(), None);
        assert_eq!(parse(&argv(&["--version"])).unwrap(), None);
        assert_eq!(parse(&argv(&["--check-update"])).unwrap(), None);
        assert_eq!(parse(&argv(&["update", "--check"])).unwrap(), None);
        assert_eq!(parse(&argv(&["update"])).unwrap(), None);
        assert_eq!(parse(&argv(&["--version", "--json"])).unwrap(), None);
        assert_eq!(parse(&argv(&["--json", "--version"])).unwrap(), None);
        assert_eq!(parse(&argv(&["-V"])).unwrap(), None);
    }

    #[test]
    fn an_unknown_verb_is_a_usage_error_and_cell_names_the_hosted_cell() {
        for bogus in [
            &["something-else"][..],
            &["bogus", "--port", "1"],
            &["--porty"],
        ] {
            let error = parse(&argv(bogus)).unwrap_err();
            assert!(error.contains("unknown command"), "{error}");
            assert!(error.contains("usage: gardend"), "{error}");
        }
        assert_eq!(parse(&argv(&["cell"])).unwrap(), Some(Command::Cell));
        assert_eq!(
            parse(&argv(&["cell", "--help"])).unwrap(),
            Some(Command::Help(Some("cell".to_string())))
        );
        assert!(parse(&argv(&["cell", "extra"])).is_err());
        assert!(parse(&argv(&["cell", "--port", "1"])).is_err());
        assert!(help_text(Some("cell")).contains("GARDEN_LOOPBACK_PORT"));
        assert_eq!(
            parse(&argv(&["home", "--json", "--profile", "/p"])).unwrap(),
            Some(Command::Home {
                profile_dir: Some("/p".to_string()),
                json: true
            })
        );
        assert!(parse(&argv(&["home", "extra"])).is_err());
        assert!(help_text(Some("home")).contains("existing:~/.sophia-mcp/profile"));
        assert!(help_text(None).contains("gardend cell"));
    }

    #[test]
    fn serve_takes_profile_and_port_in_either_spelling() {
        assert_eq!(
            parse(&argv(&["serve"])).unwrap(),
            Some(Command::Serve(ServeArgs::default()))
        );
        let expected = Some(Command::Serve(ServeArgs {
            profile: Some("/data/sophia".to_string()),
            port: Some(7700),
        }));
        assert_eq!(
            parse(&argv(&[
                "serve",
                "--profile",
                "/data/sophia",
                "--port",
                "7700"
            ]))
            .unwrap(),
            expected
        );
        assert_eq!(
            parse(&argv(&["serve", "--profile=/data/sophia", "--port=7700"])).unwrap(),
            expected
        );
        assert_eq!(
            parse(&argv(&[
                "serve",
                "--profile-dir",
                "/data/sophia",
                "--port",
                "7700"
            ]))
            .unwrap(),
            expected
        );
        assert!(parse(&argv(&["serve", "--port", "99999"]))
            .unwrap_err()
            .contains("--port"));
        assert!(parse(&argv(&["serve", "--port"]))
            .unwrap_err()
            .contains("needs a value"));
        assert!(parse(&argv(&["serve", "--bogus"]))
            .unwrap_err()
            .contains("unknown option --bogus"));
        assert!(parse(&argv(&["serve", "extra"]))
            .unwrap_err()
            .contains("unexpected argument"));
        assert!(parse(&argv(&["serve", "--profile", "a", "--profile-dir", "b"])).is_err());
        assert_eq!(
            parse(&argv(&["serve", "--help"])).unwrap(),
            Some(Command::Help(Some("serve".to_string())))
        );
    }

    #[test]
    fn token_create_reads_label_grant_expiry_and_profile_dir() {
        assert_eq!(
            parse(&argv(&[
                "token",
                "create",
                "--label",
                "lucy-phone",
                "--profile",
                "authoring",
                "--expires-days",
                "365",
                "--profile-dir",
                "/data/sophia",
                "--json",
            ]))
            .unwrap(),
            Some(Command::TokenCreate(TokenCreateArgs {
                label: "lucy-phone".to_string(),
                grant: "authoring".to_string(),
                expires_days: Some(365),
                expires_seconds: None,
                graphs: Vec::new(),
                profile_dir: Some("/data/sophia".to_string()),
                json: true,
            }))
        );
        let Some(Command::TokenCreate(defaults)) =
            parse(&argv(&["token", "create", "--label", "agent"])).unwrap()
        else {
            panic!("token create");
        };
        assert_eq!(defaults.grant, "read-only");
        assert_eq!(defaults.expires_days, None);
        let Some(Command::TokenCreate(by_alias)) = parse(&argv(&[
            "token",
            "create",
            "--label",
            "a",
            "--grant",
            "rdf-admin",
        ]))
        .unwrap() else {
            panic!("token create --grant");
        };
        assert_eq!(by_alias.grant, "rdf-admin");
        let Some(Command::TokenCreate(member)) = parse(&argv(&[
            "token", "create", "--label", "claude", "--grant", "member",
        ]))
        .unwrap() else {
            panic!("token create --grant member");
        };
        assert_eq!(member.grant, "member");
        let Some(Command::TokenCreate(member)) = parse(&argv(&[
            "token",
            "create",
            "--label",
            "claude",
            "--profile=member",
        ]))
        .unwrap() else {
            panic!("token create --profile member");
        };
        assert_eq!(
            member.grant, "member",
            "--profile stays an alias of --grant"
        );
        assert!(parse(&argv(&[
            "token",
            "create",
            "--label",
            "a",
            "--grant",
            "member",
            "--profile",
            "member"
        ]))
        .unwrap_err()
        .contains("not both"));
        assert!(parse(&argv(&["token", "create"]))
            .unwrap_err()
            .contains("--label"));
        let Some(Command::TokenCreate(by_dir)) = parse(&argv(&[
            "token",
            "create",
            "--label",
            "a",
            "--profile",
            "root",
        ]))
        .unwrap() else {
            panic!("token create --profile <dir>");
        };
        assert_eq!(
            (by_dir.profile_dir.as_deref(), by_dir.grant.as_str()),
            (Some("root"), "read-only"),
            "--profile that is not a grant id is the directory, as in every verb"
        );
        let Some(Command::TokenCreate(by_dir)) = parse(&argv(&[
            "token",
            "create",
            "--label",
            "a",
            "--grant",
            "member",
            "--profile",
            "/data/sophia",
        ]))
        .unwrap() else {
            panic!("token create --grant member --profile <dir>");
        };
        assert_eq!(by_dir.profile_dir.as_deref(), Some("/data/sophia"));
        assert_eq!(by_dir.grant, "member");
        assert!(parse(&argv(&[
            "token",
            "create",
            "--label",
            "a",
            "--profile",
            "/p",
            "--profile-dir",
            "/q"
        ]))
        .unwrap_err()
        .contains("not both"));
        assert!(parse(&argv(&[
            "token", "create", "--label", "a", "--grant", "root"
        ]))
        .unwrap_err()
        .contains("unknown grant"));
        assert!(parse(&argv(&[
            "token",
            "create",
            "--label",
            "a",
            "--expires-days",
            "soon"
        ]))
        .is_err());
        assert!(parse(&argv(&["token", "create", "--label", "a", "--json=yes"])).is_err());
    }

    #[test]
    fn token_list_and_revoke() {
        assert_eq!(
            parse(&argv(&["token", "list", "--json"])).unwrap(),
            Some(Command::TokenList {
                profile_dir: None,
                json: true
            })
        );
        assert_eq!(
            parse(&argv(&[
                "token",
                "revoke",
                "3f2a9c1e",
                "--profile-dir",
                "/p"
            ]))
            .unwrap(),
            Some(Command::TokenRevoke {
                id: "3f2a9c1e".to_string(),
                profile_dir: Some("/p".to_string())
            })
        );
        assert_eq!(
            parse(&argv(&["token", "list", "--profile", "/p"])).unwrap(),
            Some(Command::TokenList {
                profile_dir: Some("/p".to_string()),
                json: false
            })
        );
        assert_eq!(
            parse(&argv(&["token", "revoke", "3f2a", "--profile=/p"])).unwrap(),
            Some(Command::TokenRevoke {
                id: "3f2a".to_string(),
                profile_dir: Some("/p".to_string())
            })
        );
        assert!(parse(&argv(&["token", "revoke"])).is_err());
        assert!(parse(&argv(&["token", "revoke", "a", "b"])).is_err());
        assert!(parse(&argv(&["token"])).is_err());
        assert!(parse(&argv(&["token", "mint"])).is_err());
    }

    #[test]
    fn service_verbs() {
        assert_eq!(
            parse(&argv(&[
                "service",
                "install",
                "--profile",
                "/p",
                "--port",
                "7701",
                "--print"
            ]))
            .unwrap(),
            Some(Command::ServiceInstall(ServiceArgs {
                profile: Some("/p".to_string()),
                port: Some(7701),
                print: true,
            }))
        );
        assert_eq!(
            parse(&argv(&["service", "status"])).unwrap(),
            Some(Command::ServiceStatus)
        );
        assert_eq!(
            parse(&argv(&["service", "uninstall"])).unwrap(),
            Some(Command::ServiceUninstall)
        );
        assert!(parse(&argv(&["service", "restart"])).is_err());
        assert!(parse(&argv(&["service"])).is_err());
    }

    #[test]
    fn chat_key_verbs() {
        assert_eq!(
            parse(&argv(&["chat", "key", "set"])).unwrap(),
            Some(Command::ChatKeySet { profile_dir: None })
        );
        assert_eq!(
            parse(&argv(&["chat", "key", "set", "--profile", "/p"])).unwrap(),
            Some(Command::ChatKeySet {
                profile_dir: Some("/p".to_string())
            })
        );
        assert_eq!(
            parse(&argv(&["chat", "key", "clear", "--profile-dir=/p"])).unwrap(),
            Some(Command::ChatKeyClear {
                profile_dir: Some("/p".to_string())
            })
        );
        assert_eq!(
            parse(&argv(&["chat", "--help"])).unwrap(),
            Some(Command::Help(Some("chat".to_string())))
        );
        assert!(parse(&argv(&["chat"])).is_err());
        assert!(parse(&argv(&["chat", "key"])).is_err());
        assert!(parse(&argv(&["chat", "key", "rotate"])).is_err());
        assert!(
            parse(&argv(&["chat", "key", "set", "sk-or-v1-abc"])).is_err(),
            "the key is never an argument (it would land in shell history)"
        );
        assert!(help_text(Some("chat")).contains("OPENROUTER_API_KEY"));
    }

    #[test]
    fn service_enable_and_disable_verbs() {
        assert_eq!(
            parse(&argv(&["service", "enable", "choreograph"])).unwrap(),
            Some(Command::ServiceEnable {
                service: "choreograph".to_string(),
                enabled: true,
                grant: None,
                withdraw: false,
                profile_dir: None,
            })
        );
        assert_eq!(
            parse(&argv(&["service", "disable", "vehicle", "--profile", "/p"])).unwrap(),
            Some(Command::ServiceEnable {
                service: "vehicle".to_string(),
                enabled: false,
                grant: None,
                withdraw: false,
                profile_dir: Some("/p".to_string()),
            })
        );
        assert_eq!(
            parse(&argv(&[
                "service",
                "enable",
                "grapevine",
                "--grant",
                "grapevine",
                "--graph",
                "b,a"
            ]))
            .unwrap(),
            Some(Command::ServiceEnable {
                service: "grapevine".to_string(),
                enabled: true,
                grant: Some(crate::local_service_host::ServiceGrant {
                    grant: "grapevine".to_string(),
                    graphs: vec!["a".to_string(), "b".to_string()],
                }),
                withdraw: false,
                profile_dir: None,
            })
        );
        assert!(parse(&argv(&["service", "enable", "g", "--grant", "grapevine"])).is_err());
        assert!(parse(&argv(&[
            "service", "enable", "g", "--grant", "member", "--graph", "a"
        ]))
        .is_err());
        assert!(parse(&argv(&["service", "enable", "g", "--graph", "a"])).is_err());
        assert!(parse(&argv(&[
            "service",
            "disable",
            "g",
            "--grant",
            "grapevine",
            "--graph",
            "a"
        ]))
        .is_err());
        assert!(parse(&argv(&["service", "enable"])).is_err());
        assert_eq!(
            parse(&argv(&["service", "enable", "grapevine", "--no-grant"])).unwrap(),
            Some(Command::ServiceEnable {
                service: "grapevine".to_string(),
                enabled: true,
                grant: None,
                withdraw: true,
                profile_dir: None,
            })
        );
        assert!(parse(&argv(&["service", "disable", "grapevine", "--no-grant"])).is_err());
        assert!(parse(&argv(&[
            "service",
            "enable",
            "g",
            "--no-grant",
            "--grant",
            "grapevine",
            "--graph",
            "a"
        ]))
        .is_err());
        assert!(parse(&argv(&["service", "enable", "a", "b"])).is_err());
        assert!(help_text(Some("service")).contains("gardend service enable choreograph"));
        assert!(help_text(None).contains("gardend service enable | disable <id>"));
    }

    #[test]
    fn service_env_verbs() {
        assert_eq!(
            parse(&argv(&[
                "service",
                "env",
                "set",
                "ANTHROPIC_API_KEY",
                "--service",
                "vehicle"
            ]))
            .unwrap(),
            Some(Command::ServiceEnvSet {
                name: "ANTHROPIC_API_KEY".to_string(),
                service: Some("vehicle".to_string()),
                profile_dir: None,
            })
        );
        assert_eq!(
            parse(&argv(&[
                "service",
                "env",
                "unset",
                "OPENROUTER_API_KEY",
                "--profile",
                "/p"
            ]))
            .unwrap(),
            Some(Command::ServiceEnvUnset {
                name: "OPENROUTER_API_KEY".to_string(),
                service: None,
                profile_dir: Some("/p".to_string()),
            })
        );
        assert_eq!(
            parse(&argv(&["service", "env", "list"])).unwrap(),
            Some(Command::ServiceEnvList {
                service: None,
                profile_dir: None
            })
        );
        assert!(parse(&argv(&["service", "env"])).is_err());
        assert!(parse(&argv(&["service", "env", "set"])).is_err());
        assert!(
            parse(&argv(&["service", "env", "set", "KEY", "the-value"])).is_err(),
            "the value is never an argument (it would land in shell history)"
        );
        assert!(parse(&argv(&["service", "env", "list", "extra"])).is_err());
        assert!(help_text(Some("service")).contains("service env set <NAME>"));
    }

    #[test]
    fn help_names_every_verb_and_the_default_port() {
        assert_eq!(
            parse(&argv(&["--help"])).unwrap(),
            Some(Command::Help(None))
        );
        assert_eq!(
            parse(&argv(&["help", "token"])).unwrap(),
            Some(Command::Help(Some("token".to_string())))
        );
        let help = help_text(None);
        for verb in ["serve", "cell", "home", "url", "token", "service", "chat"] {
            assert!(help.contains(&format!("gardend {verb}")), "{verb}");
        }
        assert!(help.contains(&super::super::DEFAULT_PORT.to_string()));
        assert!(
            help_text(Some("serve")).contains("Open Sophia: http://127.0.0.1:<port>/#key=<key>")
        );
        for grant in GRANT_PROFILES {
            assert!(help_text(Some("token")).contains(grant), "{grant}");
        }
        assert!(
            help.contains("--grant member"),
            "the overview tells agents which grant to use"
        );
    }
}
