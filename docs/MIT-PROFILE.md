# MIT profile: known gaps

Behaviour the MIT build restores only partly, with the reason. Each entry names its spec.

## Thread tools (`maho-gateway`, `docs/cleanroom/specs/tool-integrations.md` §9)

- `thread_interrupt` always reports `background: []`. The extension API has no hook that
  lists or stops the background jobs a turn started, so only the running turn is aborted.
- `thread_create` and the reopening `thread_handoff` open the session in a tmux/cmux pane when
  one is available. Without a multiplexer they start it headless (RPC mode), which needs a Unix
  host; on Windows without a multiplexer both tools fail with `io`.
