# ADR 0003: AI features through an optional local helper process (the AI helper)

- **Status:** accepted for this fork (2026-10-28 as the fork's ADR 0002, approved by the project
  owner; renumbered 0003 when ported onto upstream 0.21, whose ADR 0002 is
  [background-thread priority](0002-background-thread-priority.md); recorded as a fork exception
  to the "Pure Rust" rule)
- **Milestone:** M6 (AI features); M6.0, the connection, is what this record describes. Port step 7
  brings only the connection; each feature arrives with its own later step.

## Names

The helper is the Python program `craft-ai` in craft-suite (`craft-suite/sidecar/`). It is not the
Rust crate `craft-ai` in storytold/craft-libs, and FilmCraft does not depend on that crate. The
client crate here is `filmcraft-sidecar` and the user sees "AI helper". Follow-up (not done):
craft-libs' `craft-ai-core` (contract for connections, consent, jobs and secret references) is the
intended shared AI layer; this helper should become one provider under it once that layer is
usable, and the Python program may need another name to end the clash.

## Context

Tracked reframing, stem separation, speech enhancement, beat detection, semantic search, upscaling
and frame interpolation all rest on neural models whose reference implementations, weights and
runtimes are Python (PyTorch, ONNX Runtime). Porting each model to pure Rust is months of work per
model and would freeze us on today's versions. FilmCraft itself must stay pure Rust: the product
we build and ship is unchanged.

## Decision

AI features run in the AI helper, a separate Python process installed by craft-suite (a `uv`
project pinned to Python 3.12). FilmCraft is its client.

1. **The app never bundles, installs or spawns Python.** The helper is started by the craft-suite
   launcher or by hand (`craft-suite/sidecar/run.sh`). FilmCraft only connects to it.
2. **Loopback JSON lines, with a token.** The helper listens on `127.0.0.1` (default port 9877)
   and the client only ever connects to `127.0.0.1`. Every request is one JSON object on one line,
   on a fresh TCP connection, answered by one line, all within one deadline (a silent or trickling
   peer fails at it). The protocol table is in `crates/sidecar/src/lib.rs`: `hello`, `job.start`,
   `job.status`, `job.cancel`, and an `error` reply for any of them. Progress is polled
   (`job.status`) rather than streamed, so a helper restart is just a refused connection. Each
   launch writes a random token to a user-only file (`~/Library/Application Support/craft-ai/token`
   on macOS, `%APPDATA%\craft-ai\token` on Windows, `$XDG_STATE_HOME/craft-ai/token` elsewhere,
   `CRAFT_AI_TOKEN_FILE` to override) and refuses requests without it, so other local users and
   programs cannot run jobs through it; job ids are random.
3. **Handshake with a protocol version.** `hello` returns `{protocol, version, features[],
   featureStates{}}`. A helper speaking another protocol is refused: the `ai.*` jobs stay disabled
   with "AI helper is version X (protocol N); this FilmCraft needs protocol M".
4. **Disabled with a reason, never missing.** With the `sidecar` feature on, the `ai.*` commands
   exist whether or not a helper runs. Without a helper, or when the helper lacks the feature, each
   job is disabled with a reason (like `transcript.generate` without Whisper). `ai.status` probes
   the helper and `ai.connect {port}` picks another port. `enabled()` only reads the cached
   handshake. Only commands whose feature exists in this build are registered: the menu shows
   Clip ▸ AI ▸ Connect AI Helper and nothing else until a feature lands. A job kind this build
   cannot apply is refused before the helper is asked, even if the helper offers it.
5. **No helper I/O on the UI thread.** The desktop app turns on `AiState::background`
   (`ai::start_in_background`) before its first `ai.status`; from then every handshake runs on a
   worker thread and `wait: true` is ignored; jobs always run on their own thread. Agents that want
   to block get it from the automation layer, which runs `ai.*` with `wait` as a polled job
   (`LONG_COMMANDS`), as it does exports; every host applies finished results before each
   command it runs (`Session::execute` polls AI jobs, as it polls mask tracking, stabilisation and
   transcription), so the CLI, MCP and the control channel finish background jobs too, and the app
   also applies them every frame. A `jobs.cancel` for an AI job is applied before any ready result
   is, so a cancel that reaches the session first always wins. The CLI and tests may block. A waited job whose result is held by a gesture replies
   `{"applied": false, "pending": true}`.
6. **Bounded, cancellable jobs.** Every job runs as an engine `Job`: progress 0 to 1 in the Events
   panel and `jobs.list`, cancelled by `jobs.cancel` (the helper is told to stop). The client caps
   reply size, result file count and total result size, and a per-job wall-clock timeout; a helper
   that stops answering fails the job.
7. **Results are files; the engine applies them.** The helper writes result files into the job's
   folder in the project's AI cache, `<media cache>/AI/<project id>/<job>/`; it never writes the
   project. The `AI` folder and the project's folder must be plain folders, not links, and the
   project's folder must resolve to a folder directly inside the resolved `AI` folder, so a link
   planted in the cache cannot send the helper's writes elsewhere. Each job folder is made
   exclusively (`create_dir`, never reused, never through a link) under a name of kind,
   milliseconds, process id and 64 random bits, so two windows or two FilmCraft instances never
   share one. The engine checks the files (inside the folder, regular files and not links, within
   the size cap) and reads them through `open_result`, which checks again on the open handle. The
   cache is kept under a size cap (default 32 GiB): starting a job deletes the oldest finished job
   folders, never one still running or waiting to be applied, nor one changed (or whose `.running`
   heartbeat was touched) in the last ten minutes; links are never followed.
8. **Stale results are dropped, not applied, and the job says so.** A job records a fingerprint
   when it starts: the session's project generation (`Session::project_generation`, moved with
   `document_epoch` by every project replacement: New, Open, the same file opened again, Close,
   Recover, New from Template, Demo), the project id, the sequence settings, and for each target
   clip the whole clip (placement, source range, speed, effects, enabled) and the media it shows
   (file, subclip range, interpretation). A job stays unfinished until its result is applied. A
   changed fingerprint (an edit, a delete, an undo, a locked target track, another project) fails
   the job with the reason ("result kept in cache"); `wait: true` returns that error. Replacing the
   project cancels its running jobs. A result never lands during a pointer press (Escape may take
   back what it did) or a dynamic trim; it waits for the next idle frame.
9. **Atomic apply.** A result is applied in one engine transaction (`Session::edit_group`): every
   step runs, and on any failure the project and history return to the snapshot taken before the
   first step; on success the steps collapse into one undo entry named for the feature.
10. **Project id.** `Project::id` is a random UUID given to a project when an AI job first needs
    it; it names the cache folder so results survive a rename or move of the project file. It is a
    fork field (`docs/project-files.md`, "Fork fields"): optional, under the JSON key the fork's
    e43ad14a build wrote, with no schema step (the fork's old v17 number means something else
    upstream). Every fork build keeps it on save, with or without the `sidecar` feature. Giving
    the id marks the project modified so it is saved. It comes from the project file, so anything
    but a UUID is replaced before it names a folder. The session remembers the id it gave and puts
    it back after an undo or redo to an older state (`ai::restamp`, from `Session::fix_state`);
    undo snapshots are not rewritten. A project made from a template starts without one. Copies of
    a project file (Save a Copy, Finder) share the id and therefore the cache folder; that is
    harmless because results are guarded by the fingerprint and the cache is pruned per job folder.
11. **Behind the `sidecar` cargo feature** (engine; forwarded by `filmcraft-ui-egui`,
    `filmcraft-automation`, `apps/filmcraft` and `apps/filmcraft-cli`). With it off, no `ai.*`
    command, socket or job code is compiled and the product behaves as upstream. The client crate
    (`crates/sidecar`, L2) uses `std::net` only (no async runtime), and all socket code is
    `cfg(not(target_arch = "wasm32"))`.
12. **Licences.** Every model the helper runs must have permissively licensed code **and
    weights**; each is listed with both licences in `craft-suite/sidecar/LICENSES.md` before it is
    added.

## Consequences

- The fork is no longer pure Rust end to end: AI features need a Python 3.12 install. The product
  binary still is, and builds without the feature are unchanged.
- A helper crash or hang costs one job, never the session: the job fails with a message and the
  project is untouched.
- Each feature (reframe, stems, speech enhance, beat grid and music fit, search, upscale and
  interpolate, generative extend) is its own later port step with its own acceptance tests against
  the scripted fake helper (`filmcraft_sidecar::fake`) and a real-helper smoke script.
