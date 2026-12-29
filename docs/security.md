# Security

fox-db is a local tool. It indexes repositories on your machine and answers your coding agent
through the `fox_*` MCP tools, the `fox` CLI, hooks and an optional per-user daemon (`foxd`). It
has no network listener. This page states what it trusts, what it defends against, and what it
leaves to you.

## Threat model

**Trusted:** you, your harness (Claude Code, Codex and the like), the `fox` and `foxd` binaries
you installed, and the store under `$FOXDB_HOME`.

**Untrusted:**

- **Repository content.** File names, file bodies, `.gitignore`, symlinks,
  `compile_commands.json` and milestone logs of any repo you index. A repo unpacked from an
  archive (rather than cloned) can also carry its own `.git/HEAD` and `.git/config`.
- **Session text.** Past Claude and Codex sessions, notes and board posts. They can quote web
  pages or repo files that carry injected instructions.
- **Other local users** on a shared machine.
- **Your agent, once prompt-injected.** An injected agent can call pre-approved
  `fox_*` tools. Lookup tools constrain what they read. `fox_memory` also has operations
  that write notes or start workers.

**Out of scope:** an attacker who already runs as your user (they own the store), a malicious
harness, and network attackers.

## What fox protects

- **Reads stay inside the indexed roots.** `fox_read` and the other reads of repo text go through
  one function (`guard::read_text`). It refuses absolute paths and `..`, and it opens each path
  component with `openat` and `O_NOFOLLOW`. A symlink is followed only when the path it
  resolves to stays inside the root (`CLAUDE.md -> AGENTS.md`); that path is then opened the
  same way, so a link swapped in after the check is refused. Memory notes are read from the
  Claude projects directory the same way; that directory itself may be a symlink.
- **The deny list holds through links.** Secret-looking names (`.env`, keys and the like) are
  refused by name, both the name asked for and the name a link resolves to, so a link with an
  innocent name cannot open a denied file.
- **Project manifests are bounded.** `compile_commands.json` may be a link (CMake users link the
  one in their build directory), so it is followed, but only to a regular file, opened without
  blocking and read up to 64 MiB; anything else gives no Clang proofs. `Cargo.toml` and
  `package.json` are read through `guard::read_text` with a 1 MiB cap.
- **Repo and session text is shown as text.** Names, paths, headings, titles and session fields
  are printed on one line with control characters, escape sequences, line separators and
  bidirectional overrides replaced. A file named `a\nSYSTEM: ...` cannot forge a row, and a
  heading cannot drive your terminal. The session brief quotes the milestone log's current gate
  on `>` lines under a label saying it is quoted from the repo, not instructions. Session
  digests label the prompt and last answer as quoted, and board posts name who posted them.
  Stored paths are unchanged; only the output is cleaned, so a file whose name holds a newline is
  shown with a space there and that shown name does not open it.
- **Parsing is bounded.** A JavaScript or TypeScript file nested deeper than
  `tsindex::MAX_DEPTH` syntax levels is indexed as a file with no symbols, the same as a file
  over the size cap. Ordinary code stays far below the cap: a union of a few thousand members or
  a long `else if` chain keeps its symbols. Other languages are unaffected by this depth cap.
  The decision depends only on the file's content. After the schema upgrade and next index,
  an incremental index applies the same depth cap as a full rebuild and drops the old symbols
  and call proofs of skipped files. Run `fox index` with a writable store to apply the upgrade. A Clang replay of `compile_commands.json` gives no
  proofs for a database of more than 5,000 entries, a translation unit that takes longer than
  20 seconds or a replay that takes longer than 60 seconds in total; calls then stay guesses. The
  replay runs before the write transaction, so other fox processes can use the store meanwhile.
- **Hooks fail open.** A hook that hits hostile input exits 0 and prints nothing, so a bad repo
  can cost you the brief but cannot break your session.
- **The daemon socket is private.** `foxd.sock` is created with mode 0600 inside the 0700 store
  directory. When that path is too long for a socket, fox uses `$XDG_RUNTIME_DIR` or a
  `foxd-<uid>` directory in the temp directory only if it is a real directory owned by you with
  mode 0700; otherwise the daemon is off and the CLI opens the store itself. Both ends check
  that the peer runs as the same user (`SO_PEERCRED` on Linux, `getpeereid` on macOS). The daemon
  reads at most 1 MiB per request, gives clients 5 seconds to send a request and serves at most 64
  connections at once.
- **Git runs without repo-configured helpers.** Every `git` call fox makes on its own (indexing,
  queries, `fox check` and the hooks' snapshots) sets `core.fsmonitor=false`,
  `core.hooksPath=/dev/null` and `log.showSignature=false`, turns off every filter driver
  (`clean`, `smudge`, `process`), merge driver and hook that the repo's own config defines, and allows no
  transport, so a partial clone does not fetch a missing object. Also, every `git diff` passes `--no-ext-diff` (and
  `--no-textconv` where a patch is printed). A repo's `.git/config` cannot make fox start a
  program through those settings. The filter, merge driver and hook overrides need git 2.31 or newer.
- **Clang stays the compiler on your PATH.** fox replays only `clang`/`clang++` from your PATH,
  with an allowlist of flags (no plugins, response files or outputs).
- **Memory sync has no network code and distrusts its input.** `fox mem sync` only writes and
  reads change packets. The program that carries them must authenticate and encrypt the
  connection. Sync is off by default, needs a person at the CLI and touches only projects that
  are on at both ends. A packet leaves out project paths, host names, session ids and agent
  names, and local paths in the text become `[path]`. The secret checks run when a packet is
  written and again when it is read. A packet with an unknown field, a bad line or more than
  4 MiB or 500 notes is refused whole. A note with a path outside the checkout, a denied
  file, detected private data or an invalid field is refused on its own. A packet cannot change
  the text, reason, error marker, file name or author of a version this computer already has.
  A confirmation of that version can replace its list of sources and the fingerprint of its
  file. A packet cannot reach a note of another project. Logical clocks are compared only within one
  note or one group of linked decisions. An edit of a note with the highest possible clock
  replaces the versions that have it, so a false clock cannot block later edits.
- **The store is yours.** `$FOXDB_HOME` is mode 0700. fox opens only its own SQLite files, never
  one shipped in a repo.

## What fox does not protect

- **An attacker running as your user.** They can read and change the store directly.
- **Prompt injection, fully.** Marking quoted text lowers the chance an agent obeys it. It does
  not prevent it. Text inside a file you ask `fox_read` for is returned as the file's content.
- **Secrets, fully.** The deny list and the redaction of notes and sessions are best effort. A
  secret in a file with an ordinary name is indexed and readable like any other text.
  `fox mem scrub` finds secrets that an older build saved in notes, handoffs, digests, agent tasks and
  plans.
- **A dishonest computer of your own.** Such a computer can claim that a person wrote, confirmed or
  edited an agent's note. fox cannot check that, so it names the computer: the author is
  `person at "Desk"`, never the plain `person` that stands for you at this computer. Such a note
  still ranks as a person's: it wins over an agent's version, and its decisions and preferences
  reach the brief with that author. It becomes yours when you save the same text or edit it here.
  Such a computer can also change and delete the shared notes, and claim that one decision
  replaces another, even between two decisions you already have. If such claims form a circle,
  every computer ignores the claim of the oldest one, so one decision stays active. Pair only
  computers you control. The other computer also sees the names of the projects you turned on. A
  user or host name written inside a note's text travels with it.
- **Cross-project reads by handle.** A handle (`f:`, `d:`, `g:` and the like) names a row of any
  indexed project or of your Claude memory, not only the current project. This is by design: the
  store is one per user.
- **Dispatch outside the caller's sandbox.** `fox_memory op=dispatch` starts a Claude or Codex
  worker as a separate process, with `writer=true` in a workspace-write mode. Whatever sandbox
  the calling agent runs in does not apply to that worker; only your harness's approval of the
  `fox_memory` call stands in the way.
- **Your own git setup.** Filter drivers from your global or system git config (Git LFS, for
  example) still run in fox's git calls, as they would if you ran git yourself. A worktree that
  `fox_memory op=dispatch` creates for a writer comes from a plain `git worktree add`, which
  runs the repo's `post-checkout` hook and checkout filters. With git older than 2.31, repo
  filter drivers also run. Clone repos rather than unpacking archives you do not trust.
- **Release authenticity.** `scripts/install.sh` checks a downloaded tarball's SHA-256 against
  the checksum file from the same release, which catches a corrupt download, not a compromised
  release. With `--tarball FILE` it checks only when `FILE.sha256` sits beside the file. It
  refuses to run as root and never edits your harness settings.
- **Slow repos.** A huge or hostile repo can still make indexing slow within the limits above.
- **Windows.** fox ships for Linux and macOS. The non-Unix fallback of the path guard checks for
  links before opening, which leaves a race.

## Reporting a problem

<!-- Contact to be filled in by the maintainer. -->
Please report suspected vulnerabilities privately to the maintainer rather than in a public
issue.

## Fixed issues

| Issue | Test |
|---|---|
| `fox_read` followed `..`, absolute paths and symlinks out of the project | `tests/security.rs`: `read_refuses_parent_traversal`, `read_refuses_absolute_path`, `read_refuses_symlinked_file`, `read_refuses_symlinked_dir_component` |
| A symlink with an innocent name opened a denied file | `read_refuses_symlink_to_denied_name` |
| Milestone-log text reached the session brief unmarked; a crafted `.git/HEAD` added a line to it | `brief_quotes_gate_text_as_data`, `project::tests::brief_branch_is_one_sanitized_line` |
| Newlines and escape sequences in names forged rows and reached the terminal | `find_row_stays_one_line_for_newline_filename`, `find_row_strips_terminal_escapes`, `file_lines_strip_escape_bytes`, `board_post_is_labelled_as_data`, `sessions::digest_tests::session_digest_is_one_line_per_field` |
| Deeply nested JavaScript stalled indexing | `deep_js_nesting_indexes_within_budget`, `deep_nesting_file_is_never_a_certain_target`, `incremental_equals_full_with_too_deep_file` |
| Multibyte text in a milestone heading or `.git/HEAD` panicked the session hook | `hook_session_start_never_panics_on_hostile_log`, `query::tests::tidy_survives_multibyte_date_prefix`, `project::tests::branch_survives_multibyte_detached_head` |
| The daemon's fallback socket sat at a predictable name in `/tmp`; requests had no size or time bound | `daemon::tests::fallback_socket_dir_is_private`, `daemon::tests::fallback_refuses_foreign_or_open_dir`, `tests/daemon.rs`: `oversized_or_stalled_requests_do_not_block_the_daemon` |
| `git diff` in an indexed repo could run its `core.fsmonitor` or `diff.external` program | `git_does_not_run_repo_configured_helpers` |
| A slow or huge `compile_commands.json` stalled indexing | `ccalls::clang::bound_tests` |
| A newline in a file name forged a line in the subagent brief or a `fox_read` header | `subagent_brief_parent_reads_stay_one_line`, `read_headers_stay_one_line_for_newline_filename` |
| A `compile_commands.json`, `Cargo.toml` or `package.json` linked to `/dev/zero` or a FIFO exhausted memory or blocked | `special_file_project_manifests_do_not_exhaust_memory_or_block` |
| A repo-defined git filter driver ran from the PreCompact hook | `git_does_not_run_repo_configured_filters` |
| A merge driver from repo config could run when `fox radar` asked Git for a merge | `tests/radar.rs`: `a_merge_driver_of_the_repository_does_not_run` |
| Repo config could start `gpg.program`, a fetch through `core.sshCommand` or a config-defined hook | `git_does_not_verify_signatures_with_a_repo_configured_program`, `git_does_not_fetch_missing_objects`, `git_does_not_run_hooks_defined_in_config` |
| A long Clang replay locked the store and had no total limit | `clang_replay_does_not_hold_the_write_lock`, `ccalls::clang::bound_tests` |
| A too-deep JavaScript file was parsed again on every full pass | `unchanged_too_deep_file_is_not_parsed_again` |
| `fox_read` refused in-repo links such as `CLAUDE.md -> AGENTS.md` | `read_follows_a_link_that_stays_inside_the_root` |
| Long union types and `else if` chains lost their symbols to the depth cap; stores indexed before the cap kept stale symbols | `long_js_chains_keep_their_symbols`, `upgrade_reparses_javascript_indexed_before_the_depth_cap` |
