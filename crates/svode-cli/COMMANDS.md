# svode command reference

`svode [--project <path>] [--space <root|space-id>] [--json] <noun> <verb> [--flags]`

Global selectors may appear before or after the command. The target is resolved once before the command runs and stays frozen:

- `--project` is absolute or relative to the current directory. Without it, the nearest directory containing `.svode/config.json` among the current directory and its ancestors is the Project; when that directory is a registered child Space of its parent Project, the parent is the Project. No registry, recent project or desktop window is consulted, and nothing is scaffolded.
- `--space` is `root` for the Project Space or a registered child Space id. Without it, the most specific ready child Space containing the current directory is used, otherwise `root`.
- Paths are relative to the selected Space. `..`, absolute paths, `.git/**`, `.svode/**` and symlink escapes are rejected by the shared path policy.

## Output and exit codes

- stdout carries only the result; warnings, diagnostics and usage go to stderr.
- With `--json`, stdout holds exactly one JSON object. Success: `{"schemaVersion":1,"ok":true,"target":{…},…result}`, where `…result` is the structured result of the shared operation in the same shape as the MCP `structuredContent` of that capability. Failure: `{"schemaVersion":1,"ok":false,"error":{"code":"…","message":"…","target":{…},…evidence}}`; `target` holds only the selectors known at the moment of failure.
- `target` holds the resolved `projectPath`, `spaceId`, `spacePath` plus command selectors such as `path`, `collection` or `id`.
- Exit `0` — success (including warnings); `1` — operation failure, including `SOURCE_BUSY` and `SOURCE_STALE`; `2` — grammar or input failure (`INVALID_ARGUMENT`, `INPUT_UNREADABLE`).
- Lists keep the bounds of the shared operation: `--limit` default 50, max 200, `--offset` from 0; Knowledge commands have their own limits.

## Runtime modes

Each command runs on the Svode headless runtime shared with `svode-mcp --project`: it opens only what its capability needs and closes it before exit, also on SIGINT/SIGTERM (exit 130/143); a write already inside its source phase completes or rolls back before the command stops. This build serves every command: reads from project sources, including `collection check`, from the index, from Git and from the Actor catalog; body writes; metadata, field, schema column and view changes; creation, deletion, structural changes and reordering; `space create`; `project create`, which needs no Project; `asset import`; Routine definitions (`routine …`), whose operational store of the owner is opened only by a Routine command; `git access verify`; `app list` and `app show`; and `app validate`, which needs no Project. `svode doctor` lists the served capabilities. Writes read and validate their input first, so grammar and input failures still exit 2.

Index-backed commands (`collection query`, `search`, `knowledge …`) check the index of their Spaces against the files before answering, with no watcher: a missing index is built, an incompatible or corrupt one is moved aside and rebuilt, and each command runs one check. Their result carries `index`: `{"status":"fresh"|"partial","verifiedAt":"<time of the check>","diagnostics":[…]}`, where `partial` means some sources could not be read and their earlier rows are kept. An index that cannot be prepared fails with `INDEX_UNAVAILABLE` and its diagnostics, never with an empty list. `space list`, `project info` and `doctor` report repository access from the evidence store shared with the desktop app, without contacting the remote; a repository never checked is `unknown` with reason `not_checked`. A write to a repository with a remote is allowed only while it is `local` or freshly `writable`: otherwise it fails before any effect with `REPOSITORY_ACCESS_DENIED`, its `status`, `reason` and a `hint`, and `git access verify` records new evidence.

Before a write, the index of the Spaces it changes is checked against the files like before an index-backed read, so the Routine events of a Collection item describe only the change of the command, not edits made meanwhile by other programs. The events are recorded for the desktop app when automatic Routines are enabled for that Collection on this device; `svode` never runs a Routine.

Device-local settings, such as that evidence store, are found in the OS config directory under the product identifier `app.svode.desktop`, like the desktop app. `SVODE_PRODUCT_IDENTIFIER` overrides the identifier for dev/QA builds that run under another one (one path segment); it never selects a target.

| Command | Capability | Standalone in this build |
|---|---|---|
| `project info` | `get_project_info` | yes |
| `project create <path> [--name --icon --description]` | `create_project` (`<path>` relative to the current directory) | yes, without a Project |
| `space list` | `list_spaces` | yes |
| `space readme read` | `read_space_readme` | yes |
| `page read --path` | `read_page` (source read with `sourceVersion`, no index or store) | yes |
| `page list [--path <dir>] [--limit --offset]` | `list_pages` | yes |
| `collection list` | `list_collections` | yes |
| `collection schema --collection` | `get_collection_schema` | yes |
| `collection template list --collection` | `list_collection_templates` (saved templates in display order, including the default designation) | yes |
| `collection query --collection [--filter-file] [--sort-file] [--limit --offset]` | `query_collection_items` | yes |
| `collection readme read --collection` | `read_collection_readme` | yes |
| `item read --path` | `read_collection_item` | yes |
| `actor list [--all-time]` | `list_actors` | yes |
| `agent list` | `list_agent_actors` (Agent Actors of the Space and, for a child Space, of root: the executors a Routine accepts) | yes |
| `search <query> [--limit --offset]` | `search_pages` | yes |
| `knowledge search <query> [--scope] [--kind …] [--limit]` | `search_knowledge` | yes |
| `knowledge node --id [--scope]` | `get_knowledge_node` | yes |
| `knowledge neighbors --id [--scope] [--edge-kind …] [--limit]` | `get_knowledge_neighbors` | yes |
| `knowledge context <query> [--scope] [--limit --text-budget] [--kind …]` | `get_related_context` | yes |
| `knowledge status [--scope]` | `get_knowledge_status` | yes |
| `git status` | `get_git_status` | yes |
| `git access verify` | CLI diagnostics: explicit verification of repository access | yes |
| `page create --parent <dir\|""> --title [--body-file\|--body] [--icon --description --cover-file] [--properties-file] [--template <slug>\|--no-template]` | `create_page` (Page, or Collection item under a Collection) | yes |
| `page write --path --body-file\|--body --source-version <token> [--title]` | `write_page` | yes |
| `page meta set --path [metadata patch]` | `update_page_metadata` | yes |
| `space readme write --body-file\|--body --source-version <token> [--title]` | `write_space_readme` | yes |
| `space meta set [metadata patch]` | `update_space_metadata` | yes |
| `collection readme write --collection --body-file\|--body --source-version <token> [--title]` | `write_collection_readme` | yes |
| `collection meta set --collection [metadata patch]` | `update_collection_metadata` | yes |
| `item write --path --body-file\|--body --source-version <token>` | `update_collection_item_body` | yes |
| `item fields set --path --fields-file` | `update_collection_item_fields` | yes |
| `item meta set --path [metadata patch]` | `update_collection_item_metadata` | yes |
| `collection create --parent <dir\|""> --title [--body-file\|--body] [--icon --description --cover-file] [--columns-file] [--views-file]` | `create_collection` | yes |
| `collection delete --collection` | `delete_collection` | yes |
| `collection check [--collection]` | `validate_collection_integrity` | yes |
| `collection column add --collection --column-file` | `add_collection_column` | yes |
| `collection column update --collection --name --patch-file` | `update_collection_column` | yes |
| `collection column delete --collection --name [--delete-values]` | `delete_collection_column` | yes |
| `collection template create --collection --title --kind [--body-file\|--body] [--icon --description --cover-file] [--properties-file]` | `create_collection_template` | yes |
| `collection view add --collection --view-file [--position]` | `add_collection_view` | yes |
| `collection view update --collection --name --patch-file` | `update_collection_view` | yes |
| `collection view delete --collection --name` | `delete_collection_view` | yes |
| `content rename --path --to` | `rename_content` | yes |
| `content move --path --to-parent <parent\|"">` | `move_content` | yes |
| `content reorder --parent <dir\|""> --child …` | `reorder_content` | yes |
| `content convert --path --to leaf` | `convert_page_to_leaf` | yes |
| `content convert --path --to collection` | `convert_to_collection` | yes |
| `page delete --path` | `delete_page` | yes |
| `item delete --path` | `delete_collection_item` | yes |
| `space reorder --id …` | `reorder_spaces` (Project level; `--space` is not used) | yes |
| `space create <folder> --name [--git-type inline\|independent\|submodule] [--icon --description]` | `create_space` (Project level; `--space` is not used) | yes |
| `asset import --path <content.md> --file <local> [--name]` | `import_asset` | yes |
| `app list` | `list_apps` | yes |
| `app show <owner>` | `get_app` | yes |
| `app validate --file <app.yaml\|->` | `validate_app_manifest` | yes, without a Project |
| `routine list [--collection] [--limit --offset]` | `list_routines` | yes |
| `routine get [--collection] --id` | `get_routine` | yes |
| `routine create [--collection] --definition-file [--confirm-automatic-execution]` | `create_routine` | yes |
| `routine update [--collection] --id --fingerprint --definition-file [--confirm-automatic-execution]` | `update_routine` | yes |
| `routine delete [--collection] --id --fingerprint` | `delete_routine` | yes |
| `guide` | `get_svode_guide` plus files-first rules | yes, without a Project |
| `doctor` | CLI diagnostics | yes, target failures are part of the result |

Flags follow the tool arguments: `collectionPath → --collection`, `path`, `from` and `contentPath → --path`, `sourcePath → --file`, `fileName → --name`, `yaml → --file`, `parentPath → --parent`, `toParent → --to-parent`, `columnName`/`viewName → --name`, `orderedChildren → --child`, `orderedSpaceIds → --id`, `nodeId → --id`, `routineId → --id`, `expectedFingerprint → --fingerprint`, `definition → --definition-file`, `folder` of `space create` → the positional `<folder>`, `path` of `project create` → the positional `<path>`, `nodeKinds → --kind`, `edgeKinds → --edge-kind`, camelCase → kebab-case. Repeated flags keep their order. `--scope` is `space` (default) or `project`.

## Structured input

Filter and sort of `collection query` are JSON arrays of the shared query shape, read with `--filter-file <path|->` and `--sort-file <path|->`. A relative path is read from the current directory, `-` reads stdin, and a command reads stdin at most once. Unreadable input is `INPUT_UNREADABLE`, invalid JSON or two `-` are `INVALID_ARGUMENT`; both exit 2 before the command runs.

## Writes

Page, owner and item writes run the shared operation of the same capability: validation, Desktop naming and rename, link and relation effects, Collection defaults and schema validation, and authorization of every affected repository before the first write. `svode` never commits to Git.

- Body: `--body-file <path>` or `--body-file -` for stdin; `--body <text>` for short inline text. Exactly one is required for `write` commands and optional for `page create`. An empty body is valid.
- Template selection: under a Collection, `page create` uses its assigned template when both options are omitted. Use `--template <slug>` for a specific template or `--no-template` to bypass the default. Omitted body inherits the selected template's Markdown, while an empty body clears the new item's root. A missing default yields a warning and an ordinary item.
- Source version: every body write (`page write`, `item write`, `space readme write`, `collection readme write`) requires `--source-version <token>`, the opaque `sourceVersion` of the JSON result of the read of that source (`page read`, `item read`, the README reads) or of the previous write, create, metadata or fields result of the same source; store and pass it whole. A missing flag is `INVALID_ARGUMENT` (exit 2) before anything runs. `page create` takes no version. Every read, write, create, metadata and fields result carries the top-level `sourceVersion` of the resulting source, and human output of a read prints it under the path.
- Safe cycle: `page read --json` → edit the body → `page write --source-version <sourceVersion>`. `SOURCE_STALE` (exit 1, `path` in the error) means the source changed after your read: nothing was written and no new version is returned, so read it again and reapply your change to the current text; never resend the old body with a fresh version. `SOURCE_BUSY` (exit 1, `path`) means another Svode operation is writing the same repository: nothing was written; retry later. If a result is lost, read the source and compare its `sourceVersion` before any retry.
- Direct edits: an agent with file access edits the text below the frontmatter of an existing Page, item or README with its own tools, keeping the frontmatter byte for byte, the line endings and the file location; Svode and the desktop app pick the edit up. The body write commands are the path for clients without file access. Frontmatter, names, structure, schema, attachments and `.svode`, `.routines`, `.templates` always change through Svode commands.
- Structured input: `--cover-file`, `--properties-file`, `--fields-file` take a JSON object from a file or `-`. A command reads stdin at most once.
- Metadata patch of `meta set`: `--title`, `--icon`, `--description`, `--cover-file` write a value; `--clear-icon`, `--clear-description`, `--clear-cover` clear the field; a missing flag keeps it. `--title` always means a title change with managed rename.
- Rename: a new title is how to rename a Page, Collection item or Collection with a README — `page meta set --title`, `item meta set --title`, a `title` in `item fields set`, `collection meta set --title`, or `--title` of `page write` and `collection readme write`. Svode renames the file or directory, rewrites links to it (including link text that followed the old name), relations (for a Collection also the relation schemas that target it) and sidebar order, and reports every changed path; continue with the path the result returns. A taken name keeps the filename with warning `filename_rename_collision`; a blocking relation schema or repository keeps it with warning `filename_rename_deferred`: fix the cause, then set the same title again. The title of a Space README (`space meta set`, `space readme write`) never renames the Space. `content rename` renames only a folder without a title, including a Collection without a README: it has no title, `collection meta set` refuses it with `FILE_NOT_FOUND`, and the rename rewrites the relation schemas that target it like `content move`. A Page, item or Collection with a README is refused with `TITLE_RENAME_REQUIRED`, a file, child Space directory or system or hidden path with `UNSUPPORTED_RENAME_TARGET`, and a refusal changes nothing. A sibling with the same name ignoring case and Unicode normalization fails with `FILE_ALREADY_EXISTS`; a case-only rename of the folder itself is allowed.
- Human output: the summary line, then each changed path. Warnings of an applied outcome (such as `filename_rename_collision`) go to stderr and keep exit 0; the JSON result carries them in `warnings`.
- A rejected write is exit 1 with the code of the shared operation, and the whole request is rolled back. `PAGE_WRITE_RECOVERY_FAILED` means restoration failed; its message names the unrestored paths, so inspect them before any retry. After any failure reread the source and apply the intent again; do not delete or hand-repair `.svode` metadata.
- Space membership: a registered child Space owns its directory and everything in it. A write addressed through the Space that registers it with a source, parent, destination, Collection or item there (Page, item and README writes, metadata and fields, `page create`, `asset import`, and the structural commands below, including `collection column` and `collection view`) fails with `PATH_IN_OTHER_SPACE` (exit 1, `path` and `spaceId` in the error) and changes nothing: run it with `--space <spaceId>` and the path relative to that Space. Reads keep their own codes.
- There is no `--force` and no confirmation.

## Structural commands

Collection create/delete, schema columns and views, content rename/move/reorder/convert, Page and item delete and child Space order run the shared structural operation of the same capability: link, backlink and relation rewrites, relation cleanup on delete, sidebar order, conversion effects, schema normalization and reverse relation schema writes, and authorization of every affected repository before the first write. `svode` never commits to Git.

- Structured input: `--columns-file` and `--views-file` take a JSON array, `--column-file`, `--view-file`, `--patch-file` and `--cover-file` a JSON object, from a file or `-`. A command reads stdin at most once.
- Ordered lists are repeated flags in their order: `content reorder --child a.md --child b.md` is the complete order of the direct children as `page list` shows them (directory-backed Pages and Collections use their `README.md` path); `space reorder --id a --id b` is the complete order of the child Spaces without `root`.
- `content move --to-parent` is a folder, Collection or folder Page (its directory or its `README.md`), a leaf Page, or `""` for the Space root. A leaf Page parent first becomes a folder Page `<name>/README.md` with its links, relations and place in the order, and a folder Page the move leaves holding nothing but its `README.md` becomes a leaf again, in the same all-or-nothing operation. The JSON result lists them in `convertedParents` (`oldPath`, `newPath`; empty without a conversion), and their paths are in `changedPaths`. A missing parent fails with `FILE_NOT_FOUND` and no folder is created; a file that is not a Markdown Page, the moved content itself or a path inside it fails with `UNSUPPORTED_MOVE_PARENT`; a taken name fails with `FILE_ALREADY_EXISTS`. A refusal changes nothing.
- A Collection, item, source, parent or destination inside a registered child Space, addressed through the Space that registers it, fails with `PATH_IN_OTHER_SPACE` before the first write, for `collection column add|update|delete` and `collection view add|update|delete` as for the other structural commands.
- `column delete` keeps stored values unless `--delete-values` is set. `view add --position` counts from 0; the end by default.
- Destructive targets are exact selectors; there is no confirmation and no `--force`. A rejected command is exit 1 with the code of the shared operation (for example `NOT_A_STANDALONE_PAGE`, `INVALID_COLLECTION_CONVERSION`, `INVALID_SPACE_ORDER`, `REPOSITORY_ACCESS_DENIED`). Reread the structure before trying again.
- `collection check` is read-only: it reports `errorCount`, `warningCount` and `issuesBySeverity` for relation targets, stored item references and stale order entries of one Collection or of every Collection in the Space. Issues are a result, not a failure (exit 0). Run it after structural files changed outside Svode (by hand, Git or another program).
- Human output: the summary line, then each changed path; `collection check` prints the counts, then one line per issue.

The JSON result is the MCP `structuredContent` of the capability, for example `page write` returns `path`, `newPath` (only after a performed rename), `sourceVersion`, `changedPaths` and `warnings`, plus `schemaVersion`, `ok` and `target` (with `path`, `collection`, `parent` or `name` selectors).

## Space creation

`space create <folder> --name <name>` creates a child Space of the root Project through the shared creation operation, with the scaffold, Git effects and storage defaults of a Space created in the desktop app. `--space` is not used: Spaces inside a child Space are not created.

- `--git-type`: `inline` (default) is a folder in the Project repository, `independent` its own repository (`git init`, a line in the Project `.gitignore`, the local Git identity of the Project copied when set), `submodule` its own repository registered as a submodule of the Project. A repository Space gets its own storage block (local strategy, binary routing with no Git LFS extensions and a 10 MB threshold); an inline Space inherits the storage of the Project.
- `<folder>` is one segment of ASCII letters, digits, `-` and `_` in the Project root and must not exist yet.
- Every affected repository is authorized before the first write, and a failure removes everything the command created; a rollback that could not remove everything names the paths left in `remaining`.
- The command never commits or syncs. The result names per repository who commits the creation: `commit.by` `desktop` with the `message` the desktop app commits with, when structural commits are on for the Project, or `manual` with `reason` `structural_commits_off` or `new_repository`. Remote, storage strategy and commit settings are changed in Svode Desktop → Settings → Git / Storage; of them `svode` only enables `lfs-s3` with `svode storage s3 enable` and connects this device to the S3 storage of a Project that uses `lfs-s3` with `svode storage s3 connect` (see `storage`).
- JSON result: `space` (`id`, `name`, `folder`, `gitType`, `icon`, `description`), `repositories` (`path` relative to the Project with `.` for the Project repository, `created`, `initialBranch`, `upstream`, `commit`), `storage` (`inherited`, `strategy`, `binaryRouting`), `settings` and `changedPaths` relative to the Project.
- Failures: `INVALID_PATH` (folder), `FILE_ALREADY_EXISTS` (folder taken or registered), `PATH_NOT_ACCESSIBLE`, `GIT_NOT_FOUND` (independent or submodule without Git), `REPOSITORY_ACCESS_DENIED`, `SOURCE_BUSY` (another writer holds the Project config), `INVALID_PROJECT_CONFIG`; a submodule in a Project without a Git repository is `SVODE_ERROR`. A refusal changes nothing.
- Human output: the summary line, `spaceId`, one line per repository with who commits the creation, `settings`, then each changed path.

## Project creation

`project create <path>` creates a new Project through the shared creation operation, with the scaffold, Git effects, storage defaults and registration of a Project created in the desktop app. It needs no Project: `--project` and `--space` are not used, and `<path>` is absolute or relative to the current directory (`.` is the current directory).

- The folder is created when missing. An existing folder without `.svode/config.json` is accepted, a Git repository included, for example your own code repository: Svode adds `.svode/`, a `README.md` and the `.gitignore` block to its working tree.
- On a protected server the folder must also have no prior Svode registration, `.svode` directory or other Svode management records.
- `--name` defaults to the folder name and is also the title of the README.
- Git: a folder without Git gets a new repository (`git init` with the initial branch of the user's `init.defaultBranch`, else `main`) when Git is found, otherwise the Project has no repository (`gitNotFound`); an existing repository gets no `git init`, its write access is checked and it is prepared like in the desktop app.
- Storage: the Project owns its storage policy: local strategy, binary routing with no Git LFS extensions and a 10 MB threshold.
- The Project is registered in the project list of this device, the one the desktop app reads (see `SVODE_PRODUCT_IDENTIFIER` above), so an open desktop app shows it on Home and in the recent projects menu without a restart. Without an OS config directory it stays unregistered with a hint to open the folder in the desktop app.
- A failure removes everything the command created; a rollback that could not remove everything names the paths left in `remaining`.
- The command never commits or syncs: a new Project commits manually until its commit settings change in Svode Desktop → Settings → Git / Storage, where remote and storage strategy are set too; of them `svode` only enables `lfs-s3` (see `storage`).
- Later commands address the new Project from its folder or with `--project <path>`; `session` in the result says so.
- JSON result: `project` (`id` in the device list or `null`, `name`, `path`, `icon`, `description`), `registration` (`registered`, else `reason` `no_device_directory` and `hint`), `repositories` (`path` `.`, `created`, `initialBranch`, `upstream` of an existing repository, `commit` with `by` `manual` and `reason` `new_repository` or `structural_commits_off`), `gitNotFound`, `storage` (`inherited`, `strategy`, `binaryRouting`), `session` (`addressing` `per_command`, `addressesCreatedProject`, `hint`), `settings` and `changedPaths` relative to the Project. Through MCP the same capability `create_project` takes an absolute `path` and answers the same result, with `session` saying whether the next calls of that MCP session address the new Project.
- Failures: `PROJECT_ALREADY_EXISTS` (the folder already holds `.svode/config.json`), `PROJECT_NESTED` (the folder lies inside another Svode Project: `project` names it and `hint` says to create a Space there with `space create` instead), `PATH_NOT_ACCESSIBLE` (not a folder or not writable), `REPOSITORY_ACCESS_DENIED` (an existing repository with a remote whose write access is not verified on this device: `git access verify` needs a Project, so the `hint` says to create the project in the desktop app with Open folder, which creates and registers it, or to ask the user), `GIT_NOT_FOUND` (an existing repository cannot be prepared without Git), `SOURCE_BUSY` (another Svode process holds the project list past the bounded wait). A refusal changes nothing.
- Human output: the summary line, `projectId`, `path`, the repository with who commits, the next step, `settings`, then each changed path.

## Assets and Apps

`asset import` copies one local regular file next to existing Markdown content through the shared managed import: `--path` is a Page, Collection item, Space README or Collection README relative to the selected Space; `--file` is absolute or relative to the current directory and is copied, never moved. Directories, symbolic links and stdin are not accepted. The copy is stored by the asset routing of its Space (local with a `.gitignore` entry, in Git, or Git LFS); a Git LFS route that is not ready refuses before any write. Readiness is the same check the desktop app runs: an S3-backed route needs Git LFS, this device connected to the S3 storage of the Project (`svode storage s3 connect`) and both bound Secrets readable from the Secret store of this device (see `secret`); a remote route needs only Git LFS and its filter on this device (a missing filter is registered with `git lfs install --local`) and never contacts the Git LFS server, so it imports while the server is unreachable, and the file is sent when the repository is published. A leaf Page becomes directory-backed first, with its links rewritten. The import authorizes the affected repository before the first write and never commits to Git; it changes no body or cover.

- JSON result: `spaceId`, canonical `contentPath` (use it for the next command), `attachmentPath` and `coverPath` relative to the Space, `markdownUrl` relative to the content, `fileName`, `mime`, `sizeBytes`, `changedPaths`.
- Human output: the summary line, `contentPath`, `attachmentPath`, `markdownUrl`, `coverPath`, then each changed path.
- Failures keep the codes of the shared operation: `INVALID_PATH`, `PATH_FORBIDDEN`, `PATH_NOT_ACCESSIBLE` (missing content, missing or non-regular source), `REPOSITORY_ACCESS_DENIED`, `SVODE_ERROR` with a `Storage:` message for an unsupported format. A Git LFS route that is not ready fails with the message `Storage: Git LFS route is not ready: <reason>` and the code and `hint` of its reason from the table of `storage`; a remote route refuses only with `LFS_TOOLING_UNAVAILABLE` (no Git LFS, or its filter cannot be registered).

`app list` lists the Apps of the selected Space: every directory owner with a direct `app.yaml` that the Space tree shows — the Space root as `.`, Pages, Collections and App-only directories — with the visibility and traversal of the tree: a marker hidden by Git ignore or Space settings gives no App, ordinary source directories inside an App are not walked, child Spaces are listed with their own `--space`. JSON result: `apps` in owner path order, each with `ownerPath`, `runtimeType` (`null` for an invalid manifest), `valid`, `diagnosticCount`, `hasReadme`. Human output: one line per App with the owner path, the runtime type or `invalid`, and `readme` or `no readme`.

`app show <owner>` describes the App at an owner directory relative to the selected Space (`.` for the Space root). JSON result: `ownerPath`, `runtimeType`, `valid`, `url` (declared URL of a process or url App, otherwise `null`), manifest `diagnostics`, and `readme`: the README the App's Description tab shows, in any name case, read like every Markdown source — `path` relative to the Space, frontmatter as `meta`, `body` without interpretation, `warnings`, `truncated` and `diagnostic`. A body over 16384 bytes is cut and `truncated` is true; read the full text from `readme.path` with your own tools or `page read`, `item read`, `collection readme read` or `space readme read`. `readme` is `null` when the owner has none; an unreadable README keeps `path` and the rest of the description with `meta` and `body` `null` and `diagnostic` (`invalid_encoding` or `unreadable`). A directory without `app.yaml` fails with `NOT_AN_APP`, a missing owner with `FILE_NOT_FOUND`, a file, a child Space or a path outside the Space with `PATH_NOT_ACCESSIBLE`. Human output: the owner path, runtime, url, diagnostics, the README path and its body.

Both commands only read: they launch no setup or start, open no URL, read no Variable or Secret value and write nothing.

`app validate --file <app.yaml|->` validates a complete app.yaml candidate from a file or stdin with the parser of the Svode App host. It needs no Project, ignores `--project` and `--space`, writes nothing, launches no App and reads no Variable or Secret value. The result is `valid`, `runtimeType`, `settingsReferences` and `diagnostics` (`code`, `path`, `message`); an invalid manifest is a result with exit 0, not a failure. Unreadable or non-UTF-8 input is `INPUT_UNREADABLE` (exit 2). Human output: `valid <type> App` and one `setting <NAME>` line per reference, or `invalid` and one line per diagnostic.

## Routines

Routine commands read and change Routine definitions through the shared Routine service. The owner is always explicit: the selected Space (`--space`, or the Space containing the current directory) is passed to the operation, and `--collection <dir>` selects one of its Collections instead. `.routines` is not an owner address. `routine run` is not part of this build: `svode` never starts a Routine, a scheduler or an agent.

- `routine list` returns bounded summaries of the owner, including invalid definitions and their diagnostics, with `total`/`limit`/`offset`, `catalogFingerprint` and the exact-owner device authority evidence (`automaticAuthorityEnabled`, `authorityDiagnostics`); it never returns the Markdown body. `routine get --id` returns the normalized `definition`, `diagnostics`, `valid` and the `fingerprint` of the definition.
- `routine create` and `routine update` take a complete definition as a JSON object (`name`, `description`, `enabled`, `trigger`, `action`, `body`) from `--definition-file <path|->`. Unknown fields are rejected by the shared decode (`SERIALIZATION_ERROR`) and an invalid definition by the service (`ROUTINE_INVALID` with `diagnostics`), before any write. The file name follows the Routine name; a taken name is `ROUTINE_NAME_CONFLICT`.
- A `run_agent` action names its executor as `agent:<id>`: take it from `svode agent list` for the same Space (a Collection owner uses the Space of its Collection), which lists exactly the executors the service accepts — the Agent Actors of the Space and, for a child Space, of root. Its result is `spaceId`, `agents` (`reference`, `name`, `description`, `ownerSpaceId` and one `binding`: `kind` `agent` with `agent` and `settings` — `setting`/`value` pairs as the agent names them, a setting left out runs with the agent's native default — or `kind` `participant`, run on each device with its default agent; no approval mode, default agent or device path) and `diagnostics` (`code` `catalog_unavailable` or `ambiguous_actor_id`, `ownerSpaceId`, `reference`, `message`); an empty or short list with diagnostics does not mean the Space has no agents. Human output prints `reference name ownerSpaceId` per agent, then one `diagnostic` line each. `actor list` returns people for actor fields, never executors.
- An enabled schedule or event Routine needs `--confirm-automatic-execution`, otherwise `ROUTINE_AUTOMATIC_CONFIRMATION_REQUIRED`. Saving never starts the Routine and never changes the automatic authority of this device.
- `routine update` and `routine delete` are compare-and-set: pass `--id` and the `--fingerprint` of your last read. A changed definition fails with `ROUTINE_FINGERPRINT_CONFLICT` and `currentFingerprint`; a missing one with `ROUTINE_NOT_FOUND`. Read it again and reapply the intent. Delete keeps run history and does not cancel an active run.
- The owner repository is authorized before the first write, and nothing is committed to Git.
- `lastRunAt` and `lastRunOrigin` come from the run history the store keeps; `svode` has no evidence of a live run and never reports one as running or finished.
- A process started from a Routine launch of the desktop app inherits its caller token (`SVODE_MCP_ROUTINE_CALLER_TOKEN`) and keeps the Routine origin: saving an enabled schedule or event Routine fails with `ROUTINE_RECURSION_GUARD`, even with `--confirm-automatic-execution`.
- JSON result: the `structuredContent` of the capability, for mutations `owner`, `routineId`, `path`, `fingerprint` (create/update), `catalogFingerprint`, `changedPaths`, `detail` (create/update) and `warnings`. Human output: `routine list` prints `routineId name trigger enabled|disabled|invalid fingerprint` per Routine, `routine get` the detail as JSON, mutations the summary line, `routineId`, `fingerprint` and each changed path.

## page read

`svode [--project <path>] [--space <root|space-id>] page read --path <relative.md> [--json]`

Reads one standalone Page from its Markdown source through the shared `read_page` operation, without the desktop app, the index or Routine stores. A directory-backed Page is read through its `README.md`; a file inside a registered child Space is read in that Space, not through the root. Human output prints the scoped Page path, a `sourceVersion: <token>` line, a blank line and the body; warnings go to stderr. JSON output:

```json
{ "schemaVersion": 1, "ok": true,
  "target": { "projectPath": "…", "spaceId": "root", "spacePath": "…", "path": "notes/today.md" },
  "page": { "meta": { "title": "…", "created": "…", "updated": "…", … }, "body": "…", "path": "notes/today.md" },
  "sourceVersion": "…" }
```

`page` has the same shape as the MCP `read_page` result. `sourceVersion` is an opaque token of the exact bytes read; store it whole and pass it to `page write --source-version`. Malformed frontmatter is a successful read with a `malformed_frontmatter` warning, and the source is never rewritten. Failures keep the codes of the shared operation: `INVALID_PATH`, `PATH_FORBIDDEN`, `NOT_A_STANDALONE_PAGE`, `FILE_NOT_FOUND`, `INVALID_SOURCE_ENCODING`, `PATH_NOT_ACCESSIBLE`.

## git access verify

`svode [--project <path>] [--space <root|space-id>] git access verify [--json]` verifies write access to the `origin` remote of the selected Space with the same shared verification as the desktop app: it pushes a Svode service ref and reads it back, leaves branches, the index and the working tree untouched and commits nothing. The result is recorded in the evidence store shared with the desktop app and returned as `repositoryAccess` (`repositoryId`, `status`, `reason`, `checkedAt`, `expiresAt`): `local` without a remote, `writable`, `read_only`, or `unknown` with its reason (`auth_required`, `offline_or_timeout`, `ambiguous_rejection`, …). Every access state is a result with exit 0; a target failure or a verification that cannot run (for example without Git) is exit 1 with its code. Human output: `repository access: <status> (<reason>)`. There is no MCP tool for it: an MCP-only client gets `REPOSITORY_ACCESS_DENIED` with a hint to this command or the desktop app.

## doctor

`svode doctor [--project <path>]` reports, without opening an index or store: `version`; `project` (`ok`, or the target error code and message); `spaces` from `space list`, each with `index.present` checked by file presence; `git` availability and versions; `secrets`: the active Secret store (`store` `file` or `system`), the path of the secrets `file` and, for an active file, its `problem` (`code`, `message`, `hint`) when it is unsafe or damaged, without touching the system password store (`secret store status` checks it); `runtime.servedTools`. It exits 0 whenever the command itself runs.

## integration

`svode [--project <path>] integration <connect|disconnect|status|sync> [--json]` manages the connection of agent clients with their own part of the integration (`claude-code`, `codex`, `opencode`, `hermes`, `pi`, `qwen-code`, `kimi-code`) to the Svode runtime in `~/.svode`, with the same connection manager as the desktop app Settings and `svode-mcp install | remove`. It changes user-level client configs, not Project data, and opens no Project; `--project` (or the Project around the current directory) only selects whose project and local client entries are checked for conflicts.

- `connect <client>` connects the whole integration: Claude Code gets the plugin `~/.claude/skills/svode` → `~/.svode/current/plugins/svode` (skill, `svode` through the plugin `bin/`, MCP server), Codex gets the skill `~/.agents/skills/svode` and a managed `[mcp_servers.svode]` entry in `~/.codex/config.toml` that starts `~/.svode/bin/svode-mcp` in automatic mode and forwards the Routine caller token (`env_vars = ["SVODE_MCP_ROUTINE_CALLER_TOKEN"]`), since Codex passes a stdio MCP server only a base environment; `sync` adds it to a managed entry written without it. Every conflict is checked before the first write: a custom `svode` entry (`CUSTOM_CONFIG_CONFLICT`), another skill at the same path (`SKILL_CONFLICT`), a project or local entry that overrides the user one (`HIGHER_PRECEDENCE_CONFLICT`); without a runtime in `~/.svode` it fails with `RUNTIME_UNAVAILABLE`. No approval setting or `allowed-tools` is written, and every other part of a config stays as it was.
- `disconnect <client>` removes only that client's part and leaves the shared skill in place; `disconnect --shared-skill` removes the shared skill once no client's part needs it, and `disconnect --all` removes every client's part and the shared skill. Only what Svode added is removed.
- `status` reports the runtime (`runtime`) and every client (`clients`: `installed` for connected, `complete`, `version`, `issues` with codes such as `custom_conflict`, `skill_conflict`, `client_policy_blocked`, `runtime_unavailable`, `incomplete`, `mcp_start_failed`, and `artifacts`).
- `sync` completes every connected client, as the desktop app does at start: a managed MCP entry of a previous desktop app becomes a full connection and a missing artifact is restored. It fails with `RECONCILE_FAILED` when a client cannot be completed. The standalone installer runs it after installing the active runtime and runs `disconnect --all` before removing it.

Agent sessions that are already open get a new skill and MCP server after a restart; `svode` itself runs the active version at once.

## secret

`svode [--project <path>] [--space <root|space-id>] secret <store|list|set|remove> [--owner device|project|space] [--json]` manages the Secret values of this device without the desktop app, with the device store and Variables the desktop app uses. These commands exist only in the CLI: `svode-mcp` has no tool for them.

The store:

- An OS account keeps Secret values in one store: the secrets file `<config dir>/secrets.json` while it exists, otherwise the system password store (Keychain on macOS, Credential Manager on Windows, Secret Service over D-Bus on Linux). `svode`, `svode-mcp`, `svode-lfs` and the desktop app always use the same one, and values of the inactive store are never read. `<config dir>` is the device config directory above: `~/.config/app.svode.desktop` on Linux (under `$XDG_CONFIG_HOME` when it is set), `~/Library/Application Support/app.svode.desktop` on macOS, with `SVODE_PRODUCT_IDENTIFIER` in place of the identifier. The file lies outside every Project, Git and `~/.svode`.
- `secret store use file` creates the empty file with mode `0600` in a `0700` directory and makes it the active store; a repeat with a usable file changes nothing. Values are not moved from the system password store: set them again. On Windows the file is not available and the command fails with `SECRET_FILE_UNSUPPORTED`.
- `secret store use system [--delete-values]` removes the file and returns to the system password store; values are not moved there either. A file that holds values is kept and the command fails with `SECRET_VALUES_PRESENT` and their number in `values` until `--delete-values` is given. An unsafe or damaged file is removed only with `--delete-values`, and its values cannot be counted (`deletedValues` is `null`).
- `secret store status` reports the active store (`kind` `file` or `system`), whether it can be used (`available`, and `problem` with `code`, `message` and `hint`), the path of the file and its number of `values`. A problem is part of the result (exit 0). The system password store is checked by reading an account Svode never writes.
- The file is JSON `{"version":1,"values":{"secret:<ULID>":"…"}}` under the keys the system password store uses, written atomically under `secrets.lock`. It is not encrypted: the file permissions are its protection. A symbolic link, a file of another account or a file accessible to group or others is refused with `SECRET_FILE_UNSAFE` and never repaired; damaged JSON or an unknown version is refused with `SECRET_FILE_INVALID` and never rewritten.

Values:

- `secret set <NAME>` reads the value only from stdin: typed in a terminal it is hidden, piped input is read to its end. One trailing line break is dropped; an empty value fails with `INVALID_ARGUMENT` (exit 2), and a value that is not UTF-8 with `INPUT_UNREADABLE`. A Secret declared in Git keeps its declaration and gets a value on this device; a new Secret is declared only locally (in `.svode/local.json` of the owner or in the device settings), so files under Git never change. A Variable of that name fails with `VARIABLES_ERROR` and `reason` `wrong_kind`, a local and a Git declaration of the same name with `reason` `collision`.
- `secret remove <NAME>` removes a local declaration with its value; a declaration in Git stays and only its value on this device is removed. A name that is not declared fails with `SECRET_NOT_FOUND`.
- `secret list` prints the declared Secrets of the owner: name, `local` or `git`, and whether this device has a value (`set` / `not set`), never the value.
- `--owner device` (default) is the device settings, shared by every Project of this OS account; `project` is the Project and `space` the selected Space (`--space`, or the Space containing the current directory; the root Space is the Project), resolved like the target of every command. `device` needs no Project.
- JSON results: `set` — `owner`, `name`, `mode`, `created`, `store` (`kind`, `file`); `remove` — `owner`, `name`, `mode`, `removedDeclaration`, `removedValue`; `list` — `owner`, `secrets` (`name`, `mode`, `hasValue`), `collisions`; `store use file` — `store`, `created`, `values`, `valuesMoved`; `store use system` — `store`, `changed`, `deletedValues`, `valuesMoved`.

`SVODE_SECRET_<NAME>`, where `<NAME>` is the Secret name with its case, overrides the value of a declared Secret of any owner when it is set and not empty. It creates no declaration and is never written to a store, so a Secret declared in Git works on a server with the variable alone. Agents, Routines, Apps and terminals that Svode launches do not inherit `SVODE_SECRET_*`; Git and `svode-lfs` do.

A refusal exits 1 with a stable `code` and a `hint` with the next step, and never contains a value:

| Code | Next step in `hint` |
|---|---|
| `SECRET_STORE_UNAVAILABLE` | `svode secret store use file`, or set `SVODE_SECRET_<NAME>` |
| `SECRET_FILE_UNSAFE` | fix the owner of the file, or `chmod 600 <path>` |
| `SECRET_FILE_INVALID` | restore the file from a backup, or delete it with `svode secret store use system --delete-values` and set the values again |
| `SECRET_NOT_FOUND` | `svode secret set <NAME>` |
| `SECRET_VALUES_PRESENT` | `svode secret store use system --delete-values` |

Security: any process running under the same OS account can read the secrets file, and the file goes into backups of the home directory. Give an S3 key access to one bucket only, and run agents under a separate OS account when that matters. Updating and removing Svode keep the file; removal names it so you can delete it yourself.

## storage

`svode [--project <path>] [--space <root|space-id>] storage <status|s3 enable|s3 connect> [--json]` shows and sets up the file storage of the selected Space on this device without the desktop app. Storage applies by the rules of the desktop app: an inline Space uses the storage of the Project, a repository Space its own (`repository` and `inheritedFromProject` in the result). These commands exist only in the CLI: `svode-mcp` has no tool for them. Secrets are named; values never appear in arguments, output, `--json` or logs.

- `storage status` reports the `strategy`, the S3 address of the Project (`s3`: `endpoint`, `bucket`, `region`, `prefix`, from `.svode/config.json`), the Secrets this device binds for it (`bindings`: `accessKey` and `secretKey` with `name` and `owner`, without values), the Git LFS state (`lfs`: `ready`, `n/a` or `missing-creds`), `ready`, and for a storage that is not ready the `problem` (`code`, `message`, `hint`) and `nextStep`. It only reads: the bound Secrets and the `svode-lfs` registration are checked, S3 is not contacted, and a problem is part of the result (exit 0).
- `storage s3 connect --access-key <NAME> --secret-key <NAME> [--owner device|project|space]` connects this device to the S3 storage of a Project that already uses `lfs-s3`. `--owner` names the owner of both Secrets as in `secret` (`device` by default; in an inline Space `space` is the Project). It authorizes the repository first, then checks Git LFS and `svode-lfs`, reads both Secrets and writes, reads and deletes a probe object under `.svode-probe/` with them. Only then it runs `git lfs install --local`, registers `svode-lfs` as the Git LFS transfer agent of the repository, records the repository in the device settings and writes `.svode/lfs-s3-agent.json`, which Git ignores and which names the device config directory, so `svode-lfs` reads the same Secret store. A failed check leaves the previous setup unchanged; a repeat with the same Secrets changes no file. Nothing is committed. JSON result: `storage` (as in `status`), `changedPaths` (relative to the Project, absolute outside it) and `committed` `false`.
- `storage s3 enable --endpoint <URL> --bucket <NAME> --region <NAME> [--prefix <PATH>] --access-key <NAME> --secret-key <NAME> [--owner device|project|space]` enables the `lfs-s3` strategy in the Project and connects this device to it, through the same implementation as the storage settings of the desktop app: the same managed files (`.gitignore`, `.gitattributes`, `.lfsconfig`, the `assets` section of `.svode/config.json`), the same transition rules and the same warnings. The binary routing the Project already has is kept; without `--prefix` the default prefix of the storage settings is used (`<project>/root`, or `<project>/<space>` for a repository Space). `lfs-s3` is enabled from the `local` strategy or again over `lfs-s3`; a Project with another active strategy keeps it (`STORAGE_STRATEGY_MISMATCH`), and an inline Space, which uses the storage of the Project, refuses with `STORAGE_STRATEGY_INHERITED`: run the command for the Project. The command authorizes the repository first, then runs every check of `connect` against the new address before the first write, so a failed check leaves the previous setup unchanged; then it applies the strategy and connects the device as `connect` does. A repeat with the same data changes no file. Nothing is committed: the desktop app commits the strategy change when its system commits are on, otherwise commit the listed files yourself. JSON result: `storage` (as in `connect`, with `binaryRouting`), `warnings` (`code` and `detail` of the storage settings warnings, also printed to stderr), `changedPaths` and `committed` `false`.
- A clone with an `origin` needs verified repository access before `enable` and `connect`: run `svode git access verify` once (see `git access verify`).

Preparing a server for an existing Project:

```bash
GIT_LFS_SKIP_SMUDGE=1 git clone <repository> project && cd project
svode git access verify
svode secret store use file
svode secret set S3_ACCESS_KEY
svode secret set S3_SECRET_KEY
svode storage s3 connect --access-key S3_ACCESS_KEY --secret-key S3_SECRET_KEY
git lfs pull
```

A refusal of `storage s3 connect` and `storage s3 enable`, of `asset import` on an S3-backed route and the `init` answer of `svode-lfs` name the same reason. `enable` and `connect` exit 1 with the stable `code` and a `hint`; the Secret codes of `secret` apply as well:

| Code | Next step in `hint` |
|---|---|
| `S3_NOT_CONNECTED` | `svode storage s3 connect --access-key <NAME> --secret-key <NAME>` |
| `STORAGE_STRATEGY_MISMATCH` | `svode storage s3 enable …`, or keep the strategy the Project chose |
| `STORAGE_STRATEGY_INHERITED` | `enable` in an inline Space: run it for the Project (`--space root`) |
| `S3_CHECK_FAILED` | check the endpoint, bucket and region and that the key may write, read and delete objects in the bucket |
| `LFS_TOOLING_UNAVAILABLE` | install `git-lfs`, or reinstall Svode to restore `svode-lfs` |

For `enable`, `STORAGE_STRATEGY_MISMATCH` also refuses a Project whose active strategy is not `local` or `lfs-s3`, or was set by a newer Svode version; its `hint` names the strategy to keep.

Enabling `lfs-s3` in a new Project from a server:

```bash
cd project
svode secret store use file
svode secret set S3_ACCESS_KEY
svode secret set S3_SECRET_KEY
svode storage s3 enable --endpoint https://s3.example.com --bucket assets --region us-east-1 --access-key S3_ACCESS_KEY --secret-key S3_SECRET_KEY
git add .gitattributes .gitignore .lfsconfig .svode/config.json && git commit -m "Update assets strategy"
```

## Codes

Context and input codes are owned by the CLI; every other code comes unchanged from the shared operation (`INVALID_PATH`, `PATH_FORBIDDEN`, `PATH_NOT_ACCESSIBLE`, `FILE_NOT_FOUND`, `INVALID_SOURCE_ENCODING`, `NOT_A_STANDALONE_PAGE`, `NOT_A_COLLECTION_ITEM`, `CONTENT_OWNER_MISMATCH`, `NOT_AN_APP`, `SPACE_NOT_FOUND`, `PATH_IN_OTHER_SPACE` with the `path` and the owning `spaceId`, `SOURCE_BUSY` and `SOURCE_STALE` with the target `path`, `INDEX_UNAVAILABLE` with `diagnostics` naming each Space and cause, `INDEX_ERROR` for a failed index query, `IO_ERROR`, Knowledge codes and others).

| Code | Meaning |
|---|---|
| `INVALID_ARGUMENT` | Unknown command/flag, missing flag, invalid JSON input or stdin named twice (exit 2) |
| `INPUT_UNREADABLE` | An input file or stdin cannot be read, or is not UTF-8 (exit 2) |
| `PROJECT_UNAVAILABLE` | The Project directory or `.svode/config.json` is missing or unreadable, or no Project contains the current directory |
| `INVALID_PROJECT_CONFIG` | `.svode/config.json` is not a valid Project config |
| `SPACE_UNAVAILABLE` | Unknown, missing or broken child Space |

## Help and version

`svode --help`, `svode <noun> --help`, `svode <noun> <verb> --help` and `svode --version` work without a Project, and every help page names a working example. Mutating commands describe the safe read → edit → write cycle and recovery, body writes with `--source-version` and the direct-edit alternative.

## Installation

The desktop app bundle ships `svode` and `svode-mcp` of the same version as sidecars next to its own executable (Linux packages place sidecars in `/usr/bin`). For scripts and CI both build without the desktop app: `cargo build --release -p svode-cli -p svode-mcp` in the Svode repository gives standalone binaries that need neither the desktop app nor its GUI libraries, and `node scripts/smoke-standalone.mjs <dir>` checks such binaries against a fresh Project. The standalone installer (`scripts/install.sh <archive>`) installs both into `~/.svode` with `PATH` setup, updates and removal; `svode integration` connects agent clients to it. Updates and removal keep the secrets file of `secret`; removal names its path when it exists.
