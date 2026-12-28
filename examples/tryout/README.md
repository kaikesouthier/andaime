# A first try that costs nothing

```sh
cargo build --release
bash examples/tryout/run.sh
```

It starts a controller, a worker and a **pretend model provider** on this computer, as your user, and tells
you where the panel is. One planner, two builders and an auditor then write two small Python files. Their
answers stand in [script.toml](script.toml), so nothing leaves the computer and nothing is paid for. Some
requests fail on purpose, as they do with real providers.

It shows how work goes through Andaime: tasks, agents, the merge gate, the end of a run. It does not show how
well a model builds. For that, follow [the quick start](../../docs/QUICKSTART.md) with a provider of your own.

| File | What it is |
|---|---|
| [run.sh](run.sh) | Starts all of it, and stops it again with Ctrl-C. |
| [andaime.toml](andaime.toml) | The controller's settings: the smallest that make a run. |
| [script.toml](script.toml) | What the pretend provider answers, and which requests fail. |
