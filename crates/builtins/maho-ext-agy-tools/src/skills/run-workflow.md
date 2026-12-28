---
name: run-workflow
description: How to write a script for the run_workflow tool. Read before the first run_workflow call.
---

# Scripts for run_workflow

Give the script inline as `Script` or as an absolute `ScriptPath`, never both. `Args` arrives in
the script as the dict `args`. The result holds what `log` recorded under `Logs:` and what the
script printed under `Output:`. A failing script reports its line; fix it and run it again.

The script runs under `python3` (3.8 or later). `await` works at the top level. Relative paths
resolve against `Cwd`, or the first of `WORKSPACES`. `CONVERSATION_ID` names this conversation.

## What a script can call

- `log(*values)`: one line of the result.
- `phase(name)`: groups the logs and agents after it.
- `agent(prompt=None, schema=None, role=None, type_name="self", workspace="inherit", model=None)`:
  describes an agent without starting it.
  - `await agent(prompt, schema)` runs it once and gives back its result.
  - `a = agent(role="Reviewer")`, then `await a(prompt, schema)` for each turn, keeps one
    conversation going. Use a handle one way or the other, not both. `del a` ends it.
  - `schema` is the JSON schema of the result and is required; `{"type": "string"}` is free text.
    An agent that stops without a result fails the script.
  - `workspace` is `inherit`, `branch` or `share`. The last two are deleted with the agent, so have
    it return a patch.
  - `model` is `inherit`, `flash_lite`, `flash`, `pro` or a model name.
- `parallel(items, fn)`: `fn(item)` for all items at once, results in order; one failure cancels the
  others.
- `pipeline(items, fn)`: the same, one item at a time.
- `with_budget(work, max_tokens=None, max_agents=None, max_seconds=None)`: runs an awaitable or a
  callable under limits and raises `BudgetExceeded` at the first one reached. Pass a callable, so
  the agents it creates count. Do not catch `BaseException` inside it.
- `tokens_used(agent_or_scope=None)`: a dict of `input_tokens`, `output_tokens`,
  `cache_read_tokens` and `total_tokens`.
- `trajectory(last=None, types=None, tools=None, min_index=None, max_index=None)`: earlier steps of
  this conversation, oldest first, with `index`, `type`, `status` and `text` or `tool`, `args`,
  `output`.

An agent sees neither the script nor the other agents: put all it needs in its prompt.

```python
phase("Find")
files = await agent("List the Rust files that call open_store(). Paths only.",
                    {"type": "array", "items": {"type": "string"}})
phase("Check")
for text in await parallel(files, lambda f: agent(f"Check how {f} uses open_store().",
                                                  {"type": "string"}, role=f"Check {f}")):
    log(text)
```
