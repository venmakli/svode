//! Command grammar: `svode [global] <noun> <verb> [--flags]`.

use clap::{Args, Parser, Subcommand, ValueEnum};

const INDEXED: &str = "Index: the index of the Space is checked against the files before the answer (built on first use). The result carries `index` (status fresh or partial); INDEX_UNAVAILABLE means no answer could be prepared from it.";

const WRITE: &str = "Safe cycle: read the current source, edit it, then write the whole result. Bodies come from --body-file <path> or --body-file - (stdin); --body <text> is for short inline text. A command reads stdin at most once. The write does not commit to Git. If it fails, the code and target say why: reread the source and apply the intent again; never delete or hand-repair .svode metadata.";

const STRUCTURAL: &str = "Structural change through the shared operation: it applies the required link, relation, order and index effects and reports every changed path. The target must be exact; there is no confirmation prompt and no --force. The change does not commit to Git. If it fails, the code and target say why: reread the structure and apply the intent again; never delete or hand-repair .svode metadata.";

fn write_help(example: &str) -> String {
    format!("{WRITE}\n\nExample:\n  {example}")
}

const TITLE_RENAME: &str = "Rename: a new title is how to rename a Page, Collection item or Collection with a README. Svode renames the file or directory, rewrites links to it (including link text that followed the old name), relations and sidebar order, and reports every changed path; continue with the path the result returns. A taken name keeps the filename with warning filename_rename_collision; a blocking relation schema or repository keeps it with warning filename_rename_deferred: fix the cause, then set the same title again. The title of a Space README never renames the Space. A Collection without a README has no title: rename it with `content rename`.";

fn title_write_help(example: &str) -> String {
    format!("{WRITE}\n\n{TITLE_RENAME}\n\nExample:\n  {example}")
}

const CONTENT_RENAME: &str = "Rename is for folders without a title, including a Collection without a README: it is renamed like a move of its directory, with the relation schemas that target it. A Page, Collection item or Collection with a README is renamed by setting its title with `meta set --title` (or `item fields set`); this command refuses it with TITLE_RENAME_REQUIRED and changes nothing. A file, a child Space directory or a system or hidden path is refused with UNSUPPORTED_RENAME_TARGET. A sibling with the same name ignoring case and Unicode normalization fails with FILE_ALREADY_EXISTS; a case-only rename of the folder itself is allowed.";

const CONTENT_MOVE: &str = "--to-parent is a folder, Collection or folder Page (its directory or its README.md), a leaf Page, or \"\" for the Space root. A leaf Page parent first becomes a folder Page <name>/README.md, with its links, relations and place in the order; a folder Page the move leaves holding nothing but its README.md becomes a leaf again, in the same operation. The JSON result lists them in convertedParents (oldPath, newPath), and their paths are in changedPaths. A missing parent fails with FILE_NOT_FOUND and no folder is created; a file that is not a Markdown Page, the moved content itself or a path inside it fails with UNSUPPORTED_MOVE_PARENT; a taken name fails with FILE_ALREADY_EXISTS. A refusal changes nothing.";

const BODY_WRITE: &str = "Safe cycle: read the source with --json and keep its sourceVersion, edit the body, then write the whole result with --source-version <token>. If the source changed after your read, the write fails with SOURCE_STALE and writes nothing: read it again and reapply your change to the current text. SOURCE_BUSY means another Svode operation is writing the same repository: retry later. The result carries the sourceVersion of the written source for the next write. Bodies come from --body-file <path> or --body-file - (stdin); --body <text> is for short inline text. A command reads stdin at most once. The write does not commit to Git; never delete or hand-repair .svode metadata.\n\nWith file access, edit the text below the frontmatter with your own tools instead and keep the frontmatter unchanged; this command is the path for clients without file access.";

fn body_write_help(example: &str) -> String {
    format!("{BODY_WRITE}\n\nExample:\n  {example}")
}

fn structural_help(example: &str) -> String {
    format!("{STRUCTURAL}\n\nExample:\n  {example}")
}

const ROUTINE_OWNER: &str = "Owner: the selected Space (--space, or the Space containing the current directory), or one of its Collections with --collection.";

const ROUTINE_WRITE: &str = "The definition is a complete JSON object (name, description, enabled, trigger, action, body) from --definition-file <path> or - for stdin; unknown fields are rejected and nothing is written. The executor of a run_agent action is an `agent:<id>` reference from `svode agent list` for the same Space. Saving a definition never starts the Routine and never enables automatic execution on this device; an enabled schedule or event Routine additionally needs --confirm-automatic-execution. The change does not commit to Git.";

const ROUTINE_CAS: &str = "Pass the routineId and the fingerprint of your last read. If the definition changed since, the command fails with ROUTINE_FINGERPRINT_CONFLICT and currentFingerprint: run `svode routine get` again and reapply the intent.";

fn routine_help(parts: &[&str], example: &str) -> String {
    let mut help = String::from(ROUTINE_OWNER);
    for part in parts {
        help.push_str("\n\n");
        help.push_str(part);
    }
    format!("{help}\n\nExample:\n  {example}")
}

#[derive(Debug, Parser)]
#[command(
    name = "svode",
    version,
    about = "Read and change Svode project data without the desktop app.",
    after_help = "Without --project the nearest Svode project containing the current directory is used; without --space the most specific ready child Space containing it, otherwise root.\n\nExamples:\n  svode --project ~/Notes page read --space root --path notes/today.md --json\n  cd ~/Notes && svode page list"
)]
pub struct Cli {
    /// Project directory: absolute or relative to the current directory.
    /// Defaults to the nearest Svode project containing the current directory.
    #[arg(long, global = true, value_name = "PATH")]
    pub project: Option<String>,
    /// Space inside the Project: `root` or a registered child Space id.
    /// Defaults to the ready child Space containing the current directory,
    /// otherwise `root`.
    #[arg(long, global = true, value_name = "root|SPACE-ID")]
    pub space: Option<String>,
    /// Print exactly one JSON object on stdout.
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Noun,
}

#[derive(Debug, Subcommand)]
pub enum Noun {
    /// The Project and its Spaces; creating a new Project.
    #[command(
        after_help = "Examples:\n  svode --project ~/Notes project info --json\n  svode project create ./acme --name Acme"
    )]
    Project {
        #[command(subcommand)]
        verb: ProjectVerb,
    },
    /// Spaces of the Project.
    #[command(
        after_help = "Examples:\n  svode --project ~/Notes space list\n  svode --project ~/Notes space readme read --space research\n  svode --project ~/Notes space create clients --name Clients --git-type independent"
    )]
    Space {
        #[command(subcommand)]
        verb: SpaceVerb,
    },
    /// Standalone Pages.
    #[command(
        after_help = "Examples:\n  svode --project ~/Notes page list --path notes\n  svode --project ~/Notes page read --path notes/today.md --json"
    )]
    Page {
        #[command(subcommand)]
        verb: PageVerb,
    },
    /// Collections: schema, items query and README.
    #[command(
        after_help = "Examples:\n  svode --project ~/Notes collection list\n  svode --project ~/Notes collection schema --collection tasks --json"
    )]
    Collection {
        #[command(subcommand)]
        verb: CollectionVerb,
    },
    /// Collection items.
    #[command(
        after_help = "Example:\n  svode --project ~/Notes item read --path tasks/fix-login.md --json"
    )]
    Item {
        #[command(subcommand)]
        verb: ItemVerb,
    },
    /// Structure of Pages, folders and Collections: folder rename, move,
    /// reorder and convert.
    #[command(
        after_help = "Example:\n  svode --project ~/Notes content move --path notes/Plan.md --to-parent archive"
    )]
    Content {
        #[command(subcommand)]
        verb: ContentVerb,
    },
    /// Actors from Git history.
    #[command(after_help = "Example:\n  svode --project ~/Notes actor list --json")]
    Actor {
        #[command(subcommand)]
        verb: ActorVerb,
    },
    /// Agent Actors a Routine of the selected Space may name as executor.
    #[command(
        after_help = "Example:\n  svode --project ~/Notes agent list --space research --json"
    )]
    Agent {
        #[command(subcommand)]
        verb: AgentVerb,
    },
    /// Full-text search of Pages in the selected Space.
    #[command(after_help = format!("{INDEXED}\n\nExample:\n  svode search \"release notes\" --limit 10 --json"))]
    Search(SearchArgs),
    /// Knowledge projection: search, nodes, neighbors, context and status.
    #[command(
        after_help = "Examples:\n  svode --project ~/Notes knowledge search \"onboarding\" --json\n  svode --project ~/Notes knowledge status"
    )]
    Knowledge {
        #[command(subcommand)]
        verb: KnowledgeVerb,
    },
    /// Git state of the selected Space.
    #[command(after_help = "Example:\n  svode --project ~/Notes git status --json")]
    Git {
        #[command(subcommand)]
        verb: GitVerb,
    },
    /// Managed file assets next to Markdown content.
    #[command(
        after_help = "Example:\n  svode --project ~/Notes asset import --path notes/today.md --file chart.png --json"
    )]
    Asset {
        #[command(subcommand)]
        verb: AssetVerb,
    },
    /// Svode Apps: list, description with README and manifest validation.
    #[command(
        after_help = "Examples:\n  svode --project ~/Notes app list --json\n  svode --project ~/Notes app show apps/board --json\n  svode app validate --file apps/board/app.yaml --json"
    )]
    App {
        #[command(subcommand)]
        verb: AppVerb,
    },
    /// Routine definitions of a Space or Collection owner.
    #[command(
        after_help = "Examples:\n  svode --project ~/Notes routine list --space root --json\n  svode --project ~/Notes routine get --collection tasks --id routine:01j9… --json"
    )]
    Routine {
        #[command(subcommand)]
        verb: RoutineVerb,
    },
    /// Product guidance and files-first rules for agents and scripts.
    #[command(after_help = "Example:\n  svode guide")]
    Guide,
    /// Read-only diagnostics of the Project, Spaces, Git and runtime.
    #[command(
        after_help = "Opens no index or store. Target problems are reported in the result.\n\nExample:\n  svode doctor --project ~/Notes --json"
    )]
    Doctor,
    /// Svode tools for the agents of the machine: skill, `svode` and MCP.
    #[command(
        after_help = "A connection refers to the Svode runtime in ~/.svode, so it follows the version of the active runtime. Only what Svode added is ever changed or removed; custom entries are reported as conflicts. --project selects the Project whose project and local client entries are checked.\n\nExamples:\n  svode integration connect codex\n  svode integration status --json"
    )]
    Integration {
        #[command(subcommand)]
        verb: IntegrationVerb,
    },
    /// Secret values of this device and the store that holds them.
    #[command(after_help = SECRET)]
    Secret {
        #[command(subcommand)]
        verb: SecretVerb,
    },
    /// File storage of the selected Space on this device: strategy, S3
    /// connection and Git LFS readiness.
    #[command(after_help = STORAGE)]
    Storage {
        #[command(subcommand)]
        verb: StorageVerb,
    },
}

const STORAGE: &str = "Storage applies to the selected Space by the rules of the desktop app: an inline Space uses the storage of the Project, a repository Space its own. Secret values never appear in arguments, output, --json or logs; Secrets are named, their values come from the device store (see `svode secret`). These commands exist only in the CLI, not in svode-mcp.\n\nExamples:\n  svode storage status\n  svode storage s3 enable --endpoint https://s3.example.com --bucket assets --region us-east-1 --access-key S3_ACCESS_KEY --secret-key S3_SECRET_KEY\n  svode storage s3 connect --access-key S3_ACCESS_KEY --secret-key S3_SECRET_KEY";

#[derive(Debug, Subcommand)]
pub enum StorageVerb {
    /// Strategy, S3 address, Secret bindings of this device, Git LFS
    /// readiness and the next step.
    #[command(
        after_help = "Read-only: checks the bound Secrets and the svode-lfs registration without changing them and without contacting S3. A storage that is not ready is a result with its `problem` (code, message, hint), exit 0.\n\nExample:\n  svode storage status --json"
    )]
    Status,
    /// S3 storage of a Project with the `lfs-s3` strategy.
    #[command(
        name = "s3",
        after_help = "Examples:\n  svode storage s3 enable --endpoint https://s3.example.com --bucket assets --region us-east-1 --access-key S3_ACCESS_KEY --secret-key S3_SECRET_KEY\n  svode storage s3 connect --access-key S3_ACCESS_KEY --secret-key S3_SECRET_KEY"
    )]
    S3 {
        #[command(subcommand)]
        verb: StorageS3Verb,
    },
}

#[derive(Debug, Subcommand)]
pub enum StorageS3Verb {
    /// Connect this device to the S3 storage of a Project that already uses
    /// `lfs-s3`.
    #[command(after_help = format!("Both Secrets must have a value on this device. The command writes, reads and deletes a probe object with them, then registers svode-lfs in Git and writes .svode/lfs-s3-agent.json, which Git ignores. Any failed check leaves the previous setup unchanged; a repeat with the same Secrets changes no file. Nothing is committed; changed files are listed. {SECRET_OWNER}\n\nExample:\n  svode storage s3 connect --access-key S3_ACCESS_KEY --secret-key S3_SECRET_KEY --owner project"))]
    Connect(S3ConnectArgs),
    /// Enable the `lfs-s3` strategy in the Project and connect this device
    /// to its S3 storage.
    #[command(after_help = format!("The Project gets the files, transition rules and warnings of the storage settings of the desktop app: `.gitignore`, `.gitattributes`, `.lfsconfig` and the `assets` section of `.svode/config.json`, with the binary routing it already has. `lfs-s3` is enabled from the `local` strategy or again over `lfs-s3`; another active strategy is not changed (STORAGE_STRATEGY_MISMATCH). An inline Space uses the storage of the Project, so the strategy is enabled for the Project, not from an inline Space (STORAGE_STRATEGY_INHERITED). Without --prefix the default prefix of the storage settings is used. Then this device is connected as with `connect`: every check runs before the first write, so a failed check leaves the previous setup unchanged; a repeat with the same data changes no file. Nothing is committed; changed files are listed. {SECRET_OWNER}\n\nExample:\n  svode storage s3 enable --endpoint https://s3.example.com --bucket assets --region us-east-1 --access-key S3_ACCESS_KEY --secret-key S3_SECRET_KEY"))]
    Enable(S3EnableArgs),
}

#[derive(Debug, Args)]
pub struct S3EnableArgs {
    /// S3 endpoint URL.
    #[arg(long, value_name = "URL")]
    pub endpoint: String,
    /// Bucket of the Project files.
    #[arg(long, value_name = "NAME")]
    pub bucket: String,
    /// Region of the bucket.
    #[arg(long, value_name = "NAME")]
    pub region: String,
    /// Key prefix of the Project files in the bucket.
    #[arg(long, value_name = "PATH", default_value = "")]
    pub prefix: String,
    #[command(flatten)]
    pub keys: S3ConnectArgs,
}

#[derive(Debug, Args)]
pub struct S3ConnectArgs {
    /// Secret that holds the access key id.
    #[arg(long, value_name = "NAME")]
    pub access_key: String,
    /// Secret that holds the secret access key.
    #[arg(long, value_name = "NAME")]
    pub secret_key: String,
    #[command(flatten)]
    pub owner: SecretOwnerArgs,
}

const SECRET: &str = "A value comes only from stdin: typing in a terminal is hidden, piped input is read to its end, one trailing line break is dropped and an empty value is refused. Values never appear in arguments, output, --json or logs. SVODE_SECRET_<NAME> in the environment overrides the value of a declared Secret and is never stored. These commands exist only in the CLI, not in svode-mcp.\n\nExamples:\n  svode secret store use file\n  svode secret set S3_ACCESS_KEY < access-key.txt\n  svode secret list --owner project --json";

const SECRET_OWNER: &str = "--owner: `device` (default) for this device, `project` for the Project, `space` for the selected Space (--space, or the Space containing the current directory; the root Space is the Project).";

#[derive(Debug, Subcommand)]
pub enum SecretVerb {
    /// The store that holds Secret values on this device.
    #[command(after_help = "Example:\n  svode secret store status")]
    Store {
        #[command(subcommand)]
        verb: SecretStoreVerb,
    },
    /// Declared Secrets of an owner and whether this device has their value.
    #[command(after_help = format!("{SECRET_OWNER}\n\nExample:\n  svode secret list --owner project --json"))]
    List(SecretOwnerArgs),
    /// Set the value of a Secret on this device from stdin.
    #[command(after_help = format!("A Secret declared in Git keeps its declaration and gets a value on this device; a new Secret is declared only locally, so files under Git do not change. {SECRET_OWNER}\n\nExamples:\n  svode secret set S3_ACCESS_KEY\n  printf %s \"$KEY\" | svode secret set S3_SECRET_KEY --owner project"))]
    Set(SecretNameArgs),
    /// Remove a local Secret with its value, or the value of a Git Secret on
    /// this device.
    #[command(after_help = format!("A local declaration is removed with its value; a declaration in Git stays and only its value on this device is removed. {SECRET_OWNER}\n\nExample:\n  svode secret remove S3_ACCESS_KEY"))]
    Remove(SecretNameArgs),
}

#[derive(Debug, Subcommand)]
pub enum SecretStoreVerb {
    /// The active store, whether it can be used, the secrets file and its
    /// number of values.
    #[command(after_help = "Example:\n  svode secret store status --json")]
    Status,
    /// Choose the store: the secrets file or the system password store.
    #[command(
        after_help = "Switching never moves values between the stores.\n\nExamples:\n  svode secret store use file\n  svode secret store use system"
    )]
    Use {
        #[command(subcommand)]
        store: SecretStoreChoice,
    },
}

#[derive(Debug, Subcommand)]
pub enum SecretStoreChoice {
    /// Create the empty secrets file (0600 in a 0700 directory) and use it.
    #[command(
        after_help = "Values are not moved from the system password store: set them again with `svode secret set`. A repeat with a usable file changes nothing. Not available on Windows.\n\nExample:\n  svode secret store use file"
    )]
    File,
    /// Remove the secrets file and use the system password store again.
    #[command(
        after_help = "A file that holds values is kept unless --delete-values is given. Values are not moved to the system password store.\n\nExample:\n  svode secret store use system --delete-values"
    )]
    System {
        /// Delete the values the secrets file holds.
        #[arg(long)]
        delete_values: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SecretOwner {
    Device,
    Project,
    Space,
}

#[derive(Debug, Args)]
pub struct SecretOwnerArgs {
    #[arg(long, value_enum, default_value_t = SecretOwner::Device)]
    pub owner: SecretOwner,
}

#[derive(Debug, Args)]
pub struct SecretNameArgs {
    /// Secret name: [A-Za-z_][A-Za-z0-9_]*.
    #[arg(value_name = "NAME")]
    pub name: String,
    #[command(flatten)]
    pub owner: SecretOwnerArgs,
}

#[derive(Debug, Subcommand)]
pub enum IntegrationVerb {
    /// Connect a client: the Svode skill, `svode` for its agent and the MCP server.
    #[command(after_help = "Example:\n  svode integration connect claude-code")]
    Connect {
        #[arg(value_parser = client_ids())]
        client: String,
    },
    /// Remove the Svode part of a client; the shared skill stays.
    #[command(
        after_help = "Examples:\n  svode integration disconnect codex\n  svode integration disconnect --shared-skill"
    )]
    Disconnect {
        #[arg(
            required_unless_present_any = ["all", "shared_skill"],
            conflicts_with_all = ["all", "shared_skill"],
            value_parser = client_ids()
        )]
        client: Option<String>,
        /// Every client's part and the shared skill.
        #[arg(long, conflicts_with = "shared_skill")]
        all: bool,
        /// The skill shared by the agents of the machine, once no client's
        /// part needs it.
        #[arg(long)]
        shared_skill: bool,
    },
    /// Status of every client and of the runtime they use.
    #[command(after_help = "Example:\n  svode integration status --json")]
    Status,
    /// Complete every connected client for the active runtime, as the
    /// desktop app does at start.
    #[command(after_help = "Example:\n  svode integration sync")]
    Sync,
}

/// Ids of the agents the connection manager gives a part of their own.
fn client_ids() -> clap::builder::PossibleValuesParser {
    clap::builder::PossibleValuesParser::new(
        svode_connect::Client::all()
            .into_iter()
            .filter(|client| client.has_own_part())
            .map(svode_connect::Client::as_str),
    )
}

#[derive(Debug, Subcommand)]
pub enum ProjectVerb {
    /// Project name, Spaces and addressing.
    #[command(after_help = "Example:\n  svode --project ~/Notes project info --json")]
    Info,
    /// Create a new Project in a folder outside any Project, with the
    /// defaults of the desktop app.
    #[command(after_help = PROJECT_CREATE)]
    Create(ProjectCreateArgs),
}

const PROJECT_CREATE: &str = "The command needs no Project: --project and --space are not used, and <PATH> is absolute or relative to the current directory. The folder is created when missing; an existing folder without .svode/config.json is accepted, including a Git repository such as your own code repository. On a protected server the folder must also have no prior Svode registration, .svode directory or other Svode management records. The project gets the scaffold, Git effects and storage defaults of a project created in the desktop app: a folder without Git gets a new repository when Git is found, an existing repository gets no git init (with a remote, its write access must already be verified on this device, else REPOSITORY_ACCESS_DENIED with a hint), and the project is registered in the project list of this device, so the desktop app shows it on Home. A folder that already holds a project fails with PROJECT_ALREADY_EXISTS. A folder inside another Svode project fails with PROJECT_NESTED: the error names that project in `project` with a `hint`; create a Space there with `svode space create` instead. A failure removes what the command created. The command does not commit or sync: a new project commits manually until its commit settings change in Svode Desktop → Settings → Git / Storage, where remote and storage are set too. Later commands address the new project from its folder or with --project <PATH>.\n\nExamples:\n  svode project create ./acme --name Acme\n  svode project create ~/code/my-app --name \"My app\" --json";

#[derive(Debug, Args)]
pub struct ProjectCreateArgs {
    /// Project folder: absolute or relative to the current directory;
    /// created when missing.
    #[arg(value_name = "PATH")]
    pub path: String,
    /// Project name, also the title of its README; the folder name when
    /// absent.
    #[arg(long)]
    pub name: Option<String>,
    #[arg(long)]
    pub icon: Option<String>,
    #[arg(long)]
    pub description: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum SpaceVerb {
    /// Root and child Spaces with their status.
    #[command(after_help = "Example:\n  svode --project ~/Notes space list")]
    List,
    /// The Space README.
    #[command(
        after_help = "Example:\n  svode --project ~/Notes space readme read --space research"
    )]
    Readme {
        #[command(subcommand)]
        verb: SpaceReadmeVerb,
    },
    /// Metadata of the Space README.
    #[command(
        after_help = "Example:\n  svode --project ~/Notes space meta set --space research --description \"Research notes\""
    )]
    Meta {
        #[command(subcommand)]
        verb: MetaVerb<NoSelector>,
    },
    /// Set the complete order of the child Spaces of the Project.
    #[command(after_help = structural_help("svode --project ~/Notes space reorder --id research --id archive"))]
    Reorder(SpaceReorderArgs),
    /// Create a child Space of the Project with the defaults of the desktop
    /// app.
    #[command(after_help = SPACE_CREATE)]
    Create(SpaceCreateArgs),
}

const SPACE_CREATE: &str = "The Space is always a child of the root Project (--space is not used) and gets the scaffold, Git effects and storage defaults of a Space created in the desktop app. --git-type inline (default) is a folder in the Project repository; independent is its own repository, for example for personal or client data; submodule is its own repository registered as a submodule of the Project. The folder must not exist: a taken folder fails with FILE_ALREADY_EXISTS, a folder that is not one segment of ASCII letters, digits, '-' and '_' with INVALID_PATH, independent or submodule without Git with GIT_NOT_FOUND. Every affected repository is authorized before the first write, and a failure removes what the command created. The command does not commit or sync: the result names per repository who commits the creation, the desktop app by the structural commit setting of the user or a manual commit. Remote, storage and commit settings are changed in Svode Desktop → Settings → Git / Storage.\n\nExamples:\n  svode --project ~/Notes space create clients --name Clients --git-type independent --json\n  svode space create research --name Research --icon 🔬";

#[derive(Debug, Args)]
pub struct SpaceCreateArgs {
    /// New folder in the Project root: one segment of ASCII letters,
    /// digits, `-` and `_`.
    #[arg(value_name = "FOLDER")]
    pub folder: String,
    /// Space name, also the title of its README.
    #[arg(long)]
    pub name: String,
    /// Git type of the Space.
    #[arg(long, value_enum, default_value_t = SpaceGitType::Inline)]
    pub git_type: SpaceGitType,
    #[arg(long)]
    pub icon: Option<String>,
    #[arg(long)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SpaceGitType {
    /// A folder in the Project repository.
    Inline,
    /// Its own repository.
    Independent,
    /// Its own repository registered as a submodule of the Project.
    Submodule,
}

impl SpaceGitType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::Independent => "independent",
            Self::Submodule => "submodule",
        }
    }
}

#[derive(Debug, Args)]
pub struct SpaceReorderArgs {
    /// Child Space id in the new order; repeat for every child Space. The
    /// pinned root Space is not listed.
    #[arg(long = "id", value_name = "SPACE-ID", required = true)]
    pub ids: Vec<String>,
}

/// Only verb of a `meta` noun: set metadata fields.
#[derive(Debug, Subcommand)]
pub enum MetaVerb<S: Args> {
    /// Set, keep or clear title, icon, description and cover.
    #[command(after_help = title_write_help("svode page meta set --path notes/today.md --icon 📝 --clear-description\n  svode item meta set --path tasks/fix-login.md --title \"Fix sign-in\"\n  svode collection meta set --collection tasks --cover-file cover.json\n  svode space meta set --space research --description \"Research notes\""))]
    Set {
        #[command(flatten)]
        selector: S,
        #[command(flatten)]
        patch: MetadataPatch,
    },
}

/// Selector of a command addressed by the target alone.
#[derive(Debug, Args)]
pub struct NoSelector {}

/// Metadata patch: a missing flag keeps the field, `--clear-*` clears it,
/// a value writes it. `--title` of a Page, item or Collection renames it.
#[derive(Debug, Args)]
pub struct MetadataPatch {
    /// New title. A Page, Collection item or Collection is renamed to match;
    /// a Space README title never renames the Space.
    #[arg(long)]
    pub title: Option<String>,
    /// New icon.
    #[arg(long)]
    pub icon: Option<String>,
    /// Clear the icon.
    #[arg(long, conflicts_with = "icon")]
    pub clear_icon: bool,
    /// New description.
    #[arg(long)]
    pub description: Option<String>,
    /// Clear the description.
    #[arg(long, conflicts_with = "description")]
    pub clear_description: bool,
    /// Cover as a JSON object from a file, or `-` for stdin.
    #[arg(long, value_name = "PATH|-")]
    pub cover_file: Option<String>,
    /// Clear the cover.
    #[arg(long, conflicts_with = "cover_file")]
    pub clear_cover: bool,
}

/// Required body of a write.
#[derive(Debug, Args)]
#[group(required = true, multiple = false)]
pub struct Body {
    /// Body from a file, or `-` for stdin.
    #[arg(long, value_name = "PATH|-")]
    pub body_file: Option<String>,
    /// Short inline body.
    #[arg(long, value_name = "TEXT")]
    pub body: Option<String>,
}

/// Optional initial body.
#[derive(Debug, Args)]
#[group(multiple = false)]
pub struct OptionalBody {
    /// Body from a file, or `-` for stdin.
    #[arg(long, value_name = "PATH|-")]
    pub body_file: Option<String>,
    /// Short inline body.
    #[arg(long, value_name = "TEXT")]
    pub body: Option<String>,
}

#[derive(Debug, Args)]
pub struct ReadmeWriteArgs {
    #[command(flatten)]
    pub body: Body,
    /// New title of the owner README. A Collection README title renames the
    /// Collection; a Space README title never renames the Space.
    #[arg(long)]
    pub title: Option<String>,
    /// `sourceVersion` of the README read this body was prepared from.
    #[arg(long, value_name = "TOKEN")]
    pub source_version: String,
}

#[derive(Debug, Subcommand)]
pub enum SpaceReadmeVerb {
    /// Read the README of the selected Space.
    #[command(
        after_help = "Example:\n  svode --project ~/Notes space readme read --space research"
    )]
    Read,
    /// Replace the README body of the selected Space.
    #[command(after_help = body_write_help("svode --project ~/Notes space readme write --space research --body-file README.draft.md --source-version 3f2a…"))]
    Write(ReadmeWriteArgs),
}

#[derive(Debug, Subcommand)]
pub enum PageVerb {
    /// Read one standalone Page from its Markdown source.
    #[command(
        after_help = "Reads the source without opening the index or Routine stores. The result carries sourceVersion, the token `page write --source-version` needs; human output prints it under the path.\n\nExamples:\n  svode --project ~/Notes page read --space root --path notes/today.md\n  \
svode --project ~/Notes page read --space research --path ideas/README.md --json"
    )]
    Read(PageReadArgs),
    /// List the Page tree of the selected Space.
    #[command(after_help = "Example:\n  svode --project ~/Notes page list --path notes --limit 20")]
    List(PageListArgs),
    /// Create a Page, or a Collection item when the parent is a Collection.
    #[command(after_help = write_help("svode --project ~/Notes page create --parent notes --title \"Weekly review\" --body-file review.md --json"))]
    Create(PageCreateArgs),
    /// Replace the body of a standalone Page.
    #[command(after_help = body_write_help("svode page read --path notes/today.md --json > today.json\n  jq -r .page.body today.json > today.md && $EDITOR today.md\n  svode page write --path notes/today.md --body-file today.md --source-version \"$(jq -r .sourceVersion today.json)\""))]
    Write(PageWriteArgs),
    /// Metadata of a standalone Page.
    #[command(
        after_help = "Example:\n  svode --project ~/Notes page meta set --path notes/today.md --icon 📝"
    )]
    Meta {
        #[command(subcommand)]
        verb: MetaVerb<PathSelector>,
    },
    /// Delete one standalone Page.
    #[command(after_help = structural_help("svode --project ~/Notes page delete --path notes/old.md"))]
    Delete(PathSelector),
}

#[derive(Debug, Args)]
pub struct PathSelector {
    /// Markdown source relative to the selected Space.
    #[arg(long, value_name = "RELATIVE.md")]
    pub path: String,
}

#[derive(Debug, Args)]
pub struct PageCreateArgs {
    /// Containing directory relative to the selected Space; `""` for the
    /// Space root. A Collection directory creates an item with its defaults.
    #[arg(long, value_name = "DIR")]
    pub parent: String,
    /// Title; the filename follows the shared naming rules.
    #[arg(long)]
    pub title: String,
    #[command(flatten)]
    pub body: OptionalBody,
    /// Icon.
    #[arg(long)]
    pub icon: Option<String>,
    /// Description.
    #[arg(long)]
    pub description: Option<String>,
    /// Cover as a JSON object from a file, or `-` for stdin.
    #[arg(long, value_name = "PATH|-")]
    pub cover_file: Option<String>,
    /// Initial Collection properties as a JSON object from a file, or `-`.
    #[arg(long, value_name = "PATH|-")]
    pub properties_file: Option<String>,
    /// Apply a template slug from the parent Collection. By default, use
    /// the Collection's assigned template if one exists.
    #[arg(long, value_name = "SLUG", conflicts_with = "no_template")]
    pub template: Option<String>,
    /// Create without a template, even when the Collection assigns a default.
    #[arg(long)]
    pub no_template: bool,
}

#[derive(Debug, Args)]
pub struct PageWriteArgs {
    /// Existing standalone Page source relative to the selected Space.
    #[arg(long, value_name = "RELATIVE.md")]
    pub path: String,
    #[command(flatten)]
    pub body: Body,
    /// New title; the Page is renamed to match, like `page meta set --title`.
    #[arg(long)]
    pub title: Option<String>,
    /// `sourceVersion` of the Page read this body was prepared from.
    #[arg(long, value_name = "TOKEN")]
    pub source_version: String,
}

#[derive(Debug, Args)]
pub struct PageReadArgs {
    /// Markdown source relative to the selected Space, e.g. `notes/today.md`
    /// or `folder/README.md` for a directory-backed Page.
    #[arg(long, value_name = "RELATIVE.md")]
    pub path: String,
}

#[derive(Debug, Args)]
pub struct PageListArgs {
    /// Directory inside the Space to list; the whole tree by default.
    #[arg(long, value_name = "DIR")]
    pub path: Option<String>,
    #[command(flatten)]
    pub page: Pagination,
}

#[derive(Debug, Args)]
pub struct Pagination {
    /// Maximum number of entries (default 50, max 200).
    #[arg(long, allow_negative_numbers = true)]
    pub limit: Option<i64>,
    /// Number of entries to skip.
    #[arg(long, allow_negative_numbers = true)]
    pub offset: Option<i64>,
}

#[derive(Debug, Subcommand)]
pub enum CollectionVerb {
    /// Collections of the selected Space.
    #[command(after_help = "Example:\n  svode --project ~/Notes collection list")]
    List,
    /// Schema of one Collection.
    #[command(
        after_help = "Example:\n  svode --project ~/Notes collection schema --collection tasks --json"
    )]
    Schema(CollectionSelector),
    /// Templates of one Collection.
    #[command(
        after_help = "Example:\n  svode --project ~/Notes collection template list --collection tasks"
    )]
    Template {
        #[command(subcommand)]
        verb: CollectionTemplateVerb,
    },
    /// Query Collection items with optional filter and sort.
    #[command(after_help = format!("Filter and sort are JSON arrays of the shared query shape, read from a file or stdin (`-`).\n\n{INDEXED}\n\nExample:\n  svode --project ~/Notes collection query --collection tasks --filter-file filter.json --limit 20 --json"))]
    Query(CollectionQueryArgs),
    /// The Collection README.
    #[command(
        after_help = "Example:\n  svode --project ~/Notes collection readme read --collection tasks"
    )]
    Readme {
        #[command(subcommand)]
        verb: CollectionReadmeVerb,
    },
    /// Metadata of the Collection README.
    #[command(
        after_help = "Example:\n  svode --project ~/Notes collection meta set --collection tasks --clear-description"
    )]
    Meta {
        #[command(subcommand)]
        verb: MetaVerb<CollectionSelector>,
    },
    /// Create a Collection: a directory with its README and schema.
    #[command(after_help = structural_help("svode --project ~/Notes collection create --parent \"\" --title Tasks --columns-file columns.json --json"))]
    Create(CollectionCreateArgs),
    /// Delete one Collection with its items.
    #[command(after_help = structural_help("svode --project ~/Notes collection delete --collection old-tasks"))]
    Delete(CollectionSelector),
    /// Read-only check of relation targets, item references and order.
    #[command(
        after_help = "Without --collection every Collection of the selected Space is checked. Run it after structural files changed outside Svode (by hand, Git or another program) and fix every reported issue.\n\nExample:\n  svode --project ~/Notes collection check --collection tasks --json"
    )]
    Check(CollectionCheckArgs),
    /// Schema columns of one Collection.
    #[command(
        after_help = "Example:\n  svode --project ~/Notes collection column add --collection tasks --column-file column.json"
    )]
    Column {
        #[command(subcommand)]
        verb: ColumnVerb,
    },
    /// Views of one Collection.
    #[command(
        after_help = "Example:\n  svode --project ~/Notes collection view add --collection tasks --view-file board.json"
    )]
    View {
        #[command(subcommand)]
        verb: ViewVerb,
    },
}

#[derive(Debug, Subcommand)]
pub enum CollectionTemplateVerb {
    /// List templates in display order, including the default designation.
    #[command(
        after_help = "Example:\n  svode --project ~/Notes collection template list --collection tasks --json"
    )]
    List(CollectionSelector),
    /// Create a reusable template with optional initial content and values.
    #[command(after_help = write_help("svode --project ~/Notes collection template create --collection tasks --title Bug --kind leaf --body-file bug.md --json"))]
    Create(CollectionTemplateCreateArgs),
}

#[derive(Debug, Clone, Copy, ValueEnum)]
#[value(rename_all = "snake_case")]
pub enum CollectionTemplateKind {
    Leaf,
    Folder,
    NestedCollection,
}

impl CollectionTemplateKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Leaf => "leaf",
            Self::Folder => "folder",
            Self::NestedCollection => "nested_collection",
        }
    }
}

#[derive(Debug, Args)]
pub struct CollectionTemplateCreateArgs {
    #[command(flatten)]
    pub collection: CollectionSelector,
    /// Title for the template head.
    #[arg(long)]
    pub title: String,
    /// Shape of the template.
    #[arg(long, value_enum)]
    pub kind: CollectionTemplateKind,
    #[command(flatten)]
    pub body: OptionalBody,
    /// Icon.
    #[arg(long)]
    pub icon: Option<String>,
    /// Description.
    #[arg(long)]
    pub description: Option<String>,
    /// Cover as a JSON object from a file, or `-` for stdin.
    #[arg(long, value_name = "PATH|-")]
    pub cover_file: Option<String>,
    /// Initial Collection properties as a JSON object from a file, or `-`.
    #[arg(long, value_name = "PATH|-")]
    pub properties_file: Option<String>,
}

#[derive(Debug, Args)]
pub struct CollectionSelector {
    /// Collection directory relative to the selected Space.
    #[arg(long, value_name = "DIR")]
    pub collection: String,
}

#[derive(Debug, Args)]
pub struct CollectionCheckArgs {
    /// Collection directory relative to the selected Space; every
    /// Collection of the Space by default.
    #[arg(long, value_name = "DIR")]
    pub collection: Option<String>,
}

#[derive(Debug, Args)]
pub struct CollectionCreateArgs {
    /// Containing directory or Page relative to the selected Space; `""`
    /// for the Space root. A leaf parent Page becomes directory-backed.
    #[arg(long, value_name = "DIR")]
    pub parent: String,
    /// Title; the directory name follows the shared naming rules.
    #[arg(long)]
    pub title: String,
    #[command(flatten)]
    pub body: OptionalBody,
    /// Icon.
    #[arg(long)]
    pub icon: Option<String>,
    /// Description.
    #[arg(long)]
    pub description: Option<String>,
    /// Cover as a JSON object from a file, or `-` for stdin.
    #[arg(long, value_name = "PATH|-")]
    pub cover_file: Option<String>,
    /// Initial schema columns as a JSON array from a file, or `-`.
    #[arg(long, value_name = "PATH|-")]
    pub columns_file: Option<String>,
    /// Initial views as a JSON array from a file, or `-`.
    #[arg(long, value_name = "PATH|-")]
    pub views_file: Option<String>,
}

/// Collection and the name of one of its columns or views.
#[derive(Debug, Args)]
pub struct NamedSelector {
    #[command(flatten)]
    pub collection: CollectionSelector,
    /// Name of the column or view.
    #[arg(long)]
    pub name: String,
}

#[derive(Debug, Subcommand)]
pub enum ColumnVerb {
    /// Add a schema column.
    #[command(after_help = structural_help("svode --project ~/Notes collection column add --collection tasks --column-file column.json"))]
    Add(ColumnAddArgs),
    /// Patch the settings of an existing column.
    #[command(after_help = structural_help("svode --project ~/Notes collection column update --collection tasks --name Status --patch-file patch.json"))]
    Update(PatchArgs),
    /// Delete a column; stored values stay unless --delete-values is set.
    #[command(after_help = structural_help("svode --project ~/Notes collection column delete --collection tasks --name Estimate --delete-values"))]
    Delete(ColumnDeleteArgs),
}

#[derive(Debug, Args)]
pub struct ColumnAddArgs {
    #[command(flatten)]
    pub collection: CollectionSelector,
    /// Column as a JSON object from a file, or `-` for stdin.
    #[arg(long, value_name = "PATH|-")]
    pub column_file: String,
}

#[derive(Debug, Args)]
pub struct PatchArgs {
    #[command(flatten)]
    pub selector: NamedSelector,
    /// Patch as a JSON object from a file, or `-` for stdin.
    #[arg(long, value_name = "PATH|-")]
    pub patch_file: String,
}

#[derive(Debug, Args)]
pub struct ColumnDeleteArgs {
    #[command(flatten)]
    pub selector: NamedSelector,
    /// Also remove the stored values from the Collection items.
    #[arg(long)]
    pub delete_values: bool,
}

#[derive(Debug, Subcommand)]
pub enum ViewVerb {
    /// Add a table, board, calendar, list or gallery view.
    #[command(after_help = structural_help("svode --project ~/Notes collection view add --collection tasks --view-file board.json --position 0"))]
    Add(ViewAddArgs),
    /// Patch an existing view.
    #[command(after_help = structural_help("svode --project ~/Notes collection view update --collection tasks --name Board --patch-file patch.json"))]
    Update(PatchArgs),
    /// Delete a view.
    #[command(after_help = structural_help("svode --project ~/Notes collection view delete --collection tasks --name Board"))]
    Delete(NamedSelector),
}

#[derive(Debug, Args)]
pub struct ViewAddArgs {
    #[command(flatten)]
    pub collection: CollectionSelector,
    /// View as a JSON object from a file, or `-` for stdin.
    #[arg(long, value_name = "PATH|-")]
    pub view_file: String,
    /// Position among the views; the end by default.
    #[arg(long)]
    pub position: Option<u64>,
}

#[derive(Debug, Args)]
pub struct CollectionQueryArgs {
    #[command(flatten)]
    pub collection: CollectionSelector,
    /// JSON filter array from a file, or `-` for stdin.
    #[arg(long, value_name = "PATH|-")]
    pub filter_file: Option<String>,
    /// JSON sort array from a file, or `-` for stdin.
    #[arg(long, value_name = "PATH|-")]
    pub sort_file: Option<String>,
    #[command(flatten)]
    pub page: Pagination,
}

#[derive(Debug, Subcommand)]
pub enum CollectionReadmeVerb {
    /// Read the README of one Collection.
    #[command(
        after_help = "Example:\n  svode --project ~/Notes collection readme read --collection tasks"
    )]
    Read(CollectionSelector),
    /// Replace the README body of one Collection.
    #[command(after_help = body_write_help("svode --project ~/Notes collection readme write --collection tasks --body-file tasks.md --source-version 3f2a…"))]
    Write(CollectionReadmeWriteArgs),
}

#[derive(Debug, Args)]
pub struct CollectionReadmeWriteArgs {
    #[command(flatten)]
    pub collection: CollectionSelector,
    #[command(flatten)]
    pub readme: ReadmeWriteArgs,
}

#[derive(Debug, Subcommand)]
pub enum ItemVerb {
    /// Read one Collection item.
    #[command(
        after_help = "Example:\n  svode --project ~/Notes item read --path tasks/fix-login.md --json"
    )]
    Read(ItemReadArgs),
    /// Replace the body of one Collection item.
    #[command(after_help = body_write_help("svode --project ~/Notes item write --path tasks/fix-login.md --body-file - --source-version 3f2a… < body.md"))]
    Write(ItemWriteArgs),
    /// Fields of one Collection item.
    #[command(
        after_help = "Example:\n  svode --project ~/Notes item fields set --path tasks/fix-login.md --fields-file fields.json"
    )]
    Fields {
        #[command(subcommand)]
        verb: ItemFieldsVerb,
    },
    /// Metadata of one Collection item.
    #[command(
        after_help = "Example:\n  svode --project ~/Notes item meta set --path tasks/fix-login.md --title \"Fix sign-in\""
    )]
    Meta {
        #[command(subcommand)]
        verb: MetaVerb<PathSelector>,
    },
    /// Delete one Collection item.
    #[command(after_help = structural_help("svode --project ~/Notes item delete --path tasks/fix-login.md"))]
    Delete(PathSelector),
}

#[derive(Debug, Subcommand)]
pub enum ContentVerb {
    /// Rename a folder without a title within its parent.
    #[command(after_help = format!("{CONTENT_RENAME}\n\n{}", structural_help("svode --project ~/Notes content rename --path notes/drafts --to notes/archive")))]
    Rename(ContentRenameArgs),
    /// Move a Page, folder or Collection under another parent.
    #[command(after_help = format!("{CONTENT_MOVE}\n\n{}", structural_help("svode --project ~/Notes content move --path notes/Plan.md --to-parent archive")))]
    Move(ContentMoveArgs),
    /// Set the complete order of the direct children of one parent.
    #[command(after_help = structural_help("svode --project ~/Notes content reorder --parent archive --child archive/b.md --child archive/a.md"))]
    Reorder(ContentReorderArgs),
    /// Convert a directory-backed Page to a leaf Page, or a Page or folder
    /// to a Collection in place.
    #[command(after_help = structural_help("svode --project ~/Notes content convert --path notes/ideas.md --to collection"))]
    Convert(ContentConvertArgs),
}

#[derive(Debug, Args)]
pub struct ContentRenameArgs {
    /// Existing folder without a title, relative to the selected Space.
    #[arg(long, value_name = "RELATIVE")]
    pub path: String,
    /// New path in the same parent.
    #[arg(long, value_name = "RELATIVE")]
    pub to: String,
}

#[derive(Debug, Args)]
pub struct ContentMoveArgs {
    /// Existing Page, folder or Collection relative to the selected Space.
    #[arg(long, value_name = "RELATIVE")]
    pub path: String,
    /// Destination parent: a folder, Collection, folder Page or its
    /// README.md, or a leaf Page, which becomes a folder Page; `""` for the
    /// Space root.
    #[arg(long, value_name = "PARENT")]
    pub to_parent: String,
}

#[derive(Debug, Args)]
pub struct ContentReorderArgs {
    /// Parent directory; `""` for the Space root.
    #[arg(long, value_name = "DIR")]
    pub parent: String,
    /// Direct child path in the new order, as `page list` shows it; repeat
    /// for every child. Directory-backed Pages and Collections use their
    /// README.md path.
    #[arg(long = "child", value_name = "RELATIVE", required = true)]
    pub children: Vec<String>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ConvertTarget {
    /// Directory-backed Page at README.md into a leaf Page.
    Leaf,
    /// Leaf Page, directory-backed Page or folder into a Collection.
    Collection,
}

#[derive(Debug, Args)]
pub struct ContentConvertArgs {
    /// Page or folder relative to the selected Space.
    #[arg(long, value_name = "RELATIVE")]
    pub path: String,
    /// Shape to convert to.
    #[arg(long, value_enum)]
    pub to: ConvertTarget,
}

#[derive(Debug, Args)]
pub struct ItemWriteArgs {
    /// Markdown source of the item relative to the selected Space.
    #[arg(long, value_name = "RELATIVE.md")]
    pub path: String,
    #[command(flatten)]
    pub body: Body,
    /// `sourceVersion` of the item read this body was prepared from.
    #[arg(long, value_name = "TOKEN")]
    pub source_version: String,
}

#[derive(Debug, Subcommand)]
pub enum ItemFieldsVerb {
    /// Atomically set system and custom fields with schema validation; a
    /// title renames the item.
    #[command(after_help = title_write_help("svode --project ~/Notes item fields set --path tasks/fix-login.md --fields-file fields.json"))]
    Set(ItemFieldsArgs),
}

#[derive(Debug, Args)]
pub struct ItemFieldsArgs {
    /// Markdown source of the item relative to the selected Space.
    #[arg(long, value_name = "RELATIVE.md")]
    pub path: String,
    /// Fields as a JSON object from a file, or `-` for stdin.
    #[arg(long, value_name = "PATH|-")]
    pub fields_file: String,
}

#[derive(Debug, Args)]
pub struct ItemReadArgs {
    /// Markdown source of the item relative to the selected Space.
    #[arg(long, value_name = "RELATIVE.md")]
    pub path: String,
}

#[derive(Debug, Subcommand)]
pub enum ActorVerb {
    /// Actor candidates for actor fields.
    #[command(after_help = "Example:\n  svode --project ~/Notes actor list --json")]
    List(ActorListArgs),
}

#[derive(Debug, Args)]
pub struct ActorListArgs {
    /// Scan all Git history instead of the recent catalog window.
    #[arg(long)]
    pub all_time: bool,
}

#[derive(Debug, Subcommand)]
pub enum AgentVerb {
    /// Agents of the selected Space and, for a child Space, of root: the
    /// `agent:<id>` references a `run_agent` Routine action accepts.
    #[command(
        after_help = "The Space is the selected one (--space, or the Space containing the current directory); a Routine of a Collection uses the Space of that Collection. Catalog diagnostics follow the agents: an empty list with diagnostics does not mean the Space has no agents. Actors for actor fields are `actor list`.\n\nExample:\n  svode --project ~/Notes agent list --space research --json"
    )]
    List,
}

#[derive(Debug, Args)]
pub struct SearchArgs {
    /// Search query.
    pub query: String,
    #[command(flatten)]
    pub page: Pagination,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum KnowledgeScope {
    Space,
    Project,
}

impl KnowledgeScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Space => "space",
            Self::Project => "project",
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum KnowledgeVerb {
    /// Search the Knowledge projection.
    #[command(after_help = format!("{INDEXED}\n\nExample:\n  svode knowledge search \"onboarding\" --kind page --limit 10 --json"))]
    Search(KnowledgeSearchArgs),
    /// One Knowledge node.
    #[command(after_help = format!("{INDEXED}\n\nExample:\n  svode knowledge node --id page:root:notes/today.md --json"))]
    Node(KnowledgeNodeArgs),
    /// Direct explicit neighbors of one Knowledge node.
    #[command(after_help = format!("{INDEXED}\n\nExample:\n  svode knowledge neighbors --id page:root:notes/today.md --edge-kind links_to --json"))]
    Neighbors(KnowledgeNeighborsArgs),
    /// Related context for a query within a text budget.
    #[command(after_help = format!("{INDEXED}\n\nExample:\n  svode knowledge context \"release plan\" --text-budget 2000 --json"))]
    Context(KnowledgeContextArgs),
    /// Freshness and counts of the Knowledge projection.
    #[command(after_help = format!("{INDEXED}\n\nExample:\n  svode knowledge status --scope project --json"))]
    Status(KnowledgeStatusArgs),
}

#[derive(Debug, Args)]
pub struct KnowledgeSearchArgs {
    /// Search query.
    pub query: String,
    /// Space (default) or the whole Project.
    #[arg(long, value_enum)]
    pub scope: Option<KnowledgeScope>,
    /// Node kind to include; repeat for several.
    #[arg(long = "kind", value_name = "KIND")]
    pub kinds: Vec<String>,
    /// Maximum number of results (default 20, max 50).
    #[arg(long)]
    pub limit: Option<u64>,
}

#[derive(Debug, Args)]
pub struct KnowledgeNodeArgs {
    /// Knowledge node id.
    #[arg(long, value_name = "NODE-ID")]
    pub id: String,
    /// Space (default) or the whole Project.
    #[arg(long, value_enum)]
    pub scope: Option<KnowledgeScope>,
}

#[derive(Debug, Args)]
pub struct KnowledgeNeighborsArgs {
    /// Knowledge node id.
    #[arg(long, value_name = "NODE-ID")]
    pub id: String,
    /// Space (default) or the whole Project.
    #[arg(long, value_enum)]
    pub scope: Option<KnowledgeScope>,
    /// Edge kind to include; repeat for several.
    #[arg(long = "edge-kind", value_name = "KIND")]
    pub edge_kinds: Vec<String>,
    /// Maximum number of neighbors (default 20, max 100).
    #[arg(long)]
    pub limit: Option<u64>,
}

#[derive(Debug, Args)]
pub struct KnowledgeContextArgs {
    /// Query to collect context for.
    pub query: String,
    /// Space (default) or the whole Project.
    #[arg(long, value_enum)]
    pub scope: Option<KnowledgeScope>,
    /// Maximum number of context nodes (default 8, max 20).
    #[arg(long)]
    pub limit: Option<u64>,
    /// Text budget in characters (default 4000, max 16000).
    #[arg(long)]
    pub text_budget: Option<u64>,
    /// Node kind to include; repeat for several.
    #[arg(long = "kind", value_name = "KIND")]
    pub kinds: Vec<String>,
}

#[derive(Debug, Args)]
pub struct KnowledgeStatusArgs {
    /// Space (default) or the whole Project.
    #[arg(long, value_enum)]
    pub scope: Option<KnowledgeScope>,
}

#[derive(Debug, Subcommand)]
pub enum GitVerb {
    /// Read-only Git status of the selected Space.
    #[command(after_help = "Example:\n  svode --project ~/Notes git status --json")]
    Status,
    /// Repository access of the selected Space.
    #[command(after_help = "Example:\n  svode --project ~/Notes git access verify --space root")]
    Access {
        #[command(subcommand)]
        verb: AccessVerb,
    },
}

#[derive(Debug, Subcommand)]
pub enum AccessVerb {
    /// Verify write access to the remote of the selected Space.
    #[command(
        after_help = "Pushes a Svode service ref to the origin remote and reads it back, the same verification as in the desktop app; branches, the index and the working tree stay untouched and nothing is committed. The result is recorded in the evidence store shared with the desktop app and printed as `repositoryAccess`: `local` (no remote), `writable`, `read_only`, or `unknown` with its reason. Every outcome is a result with exit 0; writes to a remote repository are allowed only while it is `local` or freshly `writable`. Run it when a write fails with REPOSITORY_ACCESS_DENIED.\n\nExample:\n  svode --project ~/Notes git access verify --space root --json"
    )]
    Verify,
}

#[derive(Debug, Subcommand)]
pub enum AssetVerb {
    /// Copy one local file next to the Markdown content that owns it.
    #[command(
        after_help = "The source is copied, never moved, and stored by the asset routing of its Space (local, in Git or Git LFS); a Git LFS route that is not ready refuses the import before any write. A leaf Page becomes directory-backed first, so use the returned contentPath for the next command and insert markdownUrl (or pass coverPath as a cover) yourself: the import changes no body or cover. The import does not commit to Git.\n\nExample:\n  svode --project ~/Notes asset import --path notes/today.md --file ~/Pictures/chart.png --json"
    )]
    Import(AssetImportArgs),
}

#[derive(Debug, Args)]
pub struct AssetImportArgs {
    /// Existing Page, Collection item, Space README or Collection README
    /// relative to the selected Space.
    #[arg(long, value_name = "RELATIVE.md")]
    pub path: String,
    /// Local regular file to copy: absolute or relative to the current
    /// directory. Directories, symbolic links and stdin are not accepted.
    #[arg(long, value_name = "PATH")]
    pub file: String,
    /// File name of the copy; the source file name by default.
    #[arg(long)]
    pub name: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum AppVerb {
    /// Apps of the selected Space: runtime, manifest validity and README.
    #[command(
        after_help = "Lists every directory owner with a direct app.yaml that the Space tree shows, the Space root included as `.`: runtime type, whether the manifest is valid, the number of its diagnostics and whether the owner has a README. Apps of child Spaces are listed with --space. Read-only: launches no App, opens no URL, reads no Variable or Secret value and writes nothing.\n\nExample:\n  svode --project ~/Notes app list --space root --json"
    )]
    List,
    /// One App: runtime, declared URL, manifest diagnostics and its README.
    #[command(
        after_help = "The README is the one the App's Description tab shows, in any name case, read as Markdown: its path relative to the Space, frontmatter as metadata and the body as written. The author describes there how agents work with the App. A body over 16384 bytes is cut and marked `truncated`; read the full text from its path with your own tools or the reader of that source (`page read`, `item read`, `collection readme read`, `space readme read`). An App without README has `readme: null`; an unreadable README is reported in `readme.diagnostic`. A directory without app.yaml fails with NOT_AN_APP. Read-only: launches no App, opens no URL, reads no Variable or Secret value and writes nothing.\n\nExamples:\n  svode --project ~/Notes app show apps/board --json\n  svode --project ~/Notes app show . --space research"
    )]
    Show(AppShowArgs),
    /// Validate a complete app.yaml candidate without a Project.
    #[command(
        after_help = "Read-only: uses the same safe parser as the Svode App host, writes nothing, launches no App and reads no Variable or Secret value. An invalid manifest is a result, not a failure: `valid` is false, `diagnostics` name each problem, and the exit status is 0. Validate the complete candidate before writing app.yaml and again after edits.\n\nExamples:\n  svode app validate --file apps/board/app.yaml --json\n  cat app.yaml | svode app validate --file -"
    )]
    Validate(AppValidateArgs),
}

#[derive(Debug, Args)]
pub struct AppShowArgs {
    /// App owner directory relative to the selected Space, as `app list`
    /// prints it; `.` for the Space root.
    #[arg(value_name = "OWNER")]
    pub owner: String,
}

#[derive(Debug, Args)]
pub struct AppValidateArgs {
    /// app.yaml candidate as UTF-8 text from a file, or `-` for stdin.
    #[arg(long, value_name = "PATH|-")]
    pub file: String,
}

#[derive(Debug, Subcommand)]
pub enum RoutineVerb {
    /// Routine summaries of one owner, including invalid definitions.
    #[command(after_help = routine_help(&[], "svode --project ~/Notes routine list --space root --collection tasks --json"))]
    List(RoutineListArgs),
    /// One normalized Routine definition with its diagnostics and
    /// fingerprint.
    #[command(after_help = routine_help(&[], "svode --project ~/Notes routine get --collection tasks --id routine:01j9… --json"))]
    Get(RoutineGetArgs),
    /// Create one Routine in its owner under a canonical file name.
    #[command(after_help = routine_help(&[ROUTINE_WRITE], "svode --project ~/Notes routine create --collection tasks --definition-file review.json --json"))]
    Create(RoutineCreateArgs),
    /// Replace one Routine definition by fingerprint compare-and-set.
    #[command(after_help = routine_help(&[ROUTINE_WRITE, ROUTINE_CAS], "svode --project ~/Notes routine update --collection tasks --id routine:01j9… --fingerprint 3f2a… --definition-file review.json"))]
    Update(RoutineUpdateArgs),
    /// Delete one Routine definition by fingerprint compare-and-set; run
    /// history stays and an active run is not cancelled.
    #[command(after_help = routine_help(&[ROUTINE_CAS, "The change does not commit to Git."], "svode --project ~/Notes routine delete --collection tasks --id routine:01j9… --fingerprint 3f2a…"))]
    Delete(RoutineDeleteArgs),
}

/// Owner of a Routine command inside the selected Space.
#[derive(Debug, Args)]
pub struct RoutineOwner {
    /// Collection owner directory relative to the selected Space; the
    /// Space itself by default.
    #[arg(long, value_name = "DIR")]
    pub collection: Option<String>,
}

#[derive(Debug, Args)]
pub struct RoutineListArgs {
    #[command(flatten)]
    pub owner: RoutineOwner,
    #[command(flatten)]
    pub page: Pagination,
}

#[derive(Debug, Args)]
pub struct RoutineGetArgs {
    #[command(flatten)]
    pub owner: RoutineOwner,
    /// Routine id from `routine list`.
    #[arg(long, value_name = "ROUTINE-ID")]
    pub id: String,
}

#[derive(Debug, Args)]
pub struct RoutineCreateArgs {
    #[command(flatten)]
    pub owner: RoutineOwner,
    /// Complete definition as a JSON object from a file, or `-` for stdin.
    #[arg(long, value_name = "PATH|-")]
    pub definition_file: String,
    /// Acknowledge that an enabled schedule or event Routine may run
    /// automatically once this device grants authority.
    #[arg(long)]
    pub confirm_automatic_execution: bool,
}

#[derive(Debug, Args)]
pub struct RoutineUpdateArgs {
    #[command(flatten)]
    pub owner: RoutineOwner,
    /// Routine id from `routine list`.
    #[arg(long, value_name = "ROUTINE-ID")]
    pub id: String,
    /// Fingerprint of the last read of this Routine.
    #[arg(long)]
    pub fingerprint: String,
    /// Complete definition as a JSON object from a file, or `-` for stdin.
    #[arg(long, value_name = "PATH|-")]
    pub definition_file: String,
    /// Acknowledge that an enabled schedule or event Routine may run
    /// automatically once this device grants authority.
    #[arg(long)]
    pub confirm_automatic_execution: bool,
}

#[derive(Debug, Args)]
pub struct RoutineDeleteArgs {
    #[command(flatten)]
    pub owner: RoutineOwner,
    /// Routine id from `routine list`.
    #[arg(long, value_name = "ROUTINE-ID")]
    pub id: String,
    /// Fingerprint of the last read of this Routine.
    #[arg(long)]
    pub fingerprint: String,
}
