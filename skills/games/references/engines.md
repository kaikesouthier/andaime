# Godot, Unity and Unreal without a window

Checked in December 2026 against the manuals of Godot 4.8, Unity 6.7 and Unreal 5.9. Read the project's own version
first: `config/features` in `project.godot`, `ProjectSettings/ProjectVersion.txt`, `EngineAssociation` in the
`.uproject`. Never open a project with a newer editor on the side: it rewrites files. No engine or no licence on the
machine? Say so, and say which part nobody has run.

## Holds for all of them

- **A number changed only in the script often changes nothing.** The value of an exported or serialized field is stored
  in the scene or prefab and wins over the default in the code. Search the field's name in the scene files too.
- Renaming such a field loses the stored values. Unity: `[FormerlySerializedAs("oldName")]`. Godot: rename it in each
  `.tscn` and `.tres` as well.
- A scene file saved by another editor version differs in hundreds of lines. Hand in only the lines your change needs.
- Pink surfaces in Unity: the shader did not compile, or it belongs to another render pipeline than the project's.

## Godot: commands

```sh
godot --headless --path . --import                                    # first, after each fresh checkout
godot --headless --path . --check-only --script res://player.gd       # exit code 1 when it does not parse
godot --headless --path . --fixed-fps 60 --quit-after 1800 > run.log 2>&1   # 1800 frames are 30 s of play
grep -E "SCRIPT ERROR|ERROR:|Parse Error" run.log
godot --headless --path . --export-release "Linux" /full/path/game.x86_64   # name from export_presets.cfg
```

- `--check-only` does not know autoloads: "Identifier not found" with such a name is no fault there. Play the project.
- A script error while playing neither ends the game nor changes the exit code. Only the log shows it.
- `--fixed-fps` does not wait for the clock, so long rounds take moments. A high `Engine.time_scale` is no replacement:
  it makes each physics step longer and collisions less exact.
- `--headless` draws nothing. Pictures: `--write-movie shots/f.png --fixed-fps 10 --quit-after 100`, with a display (a
  virtual one will do).
- Export needs the templates of exactly this version, and the target folder must exist.

**Let a bot play:** read the player's name and the seed from `OS.get_cmdline_user_args()` (all that stands after `--`),
call `seed(n)`, press with `Input.action_press("jump")` and `Input.action_release("jump")`, print one line of state per
second, end with `get_tree().quit(0)` or `quit(1)`. `action_press` does not reach `_input()`; for that use
`Input.parse_input_event()`.

## Godot: traps

- `move_and_slide()` multiplies by the step itself. `velocity` is per second and never times `delta`; gravity and
  acceleration are. Call it in `_physics_process` only.
- On a 144 Hz screen movement at 60 steps jerks. Physics interpolation is off by default. With it on, move things only
  in `_physics_process` and call `reset_physics_interpolation()` after a jump to another place.
- `get_tree().create_timer(2.0)` runs on during a pause; pass `false` as second argument. A pause menu needs the process
  mode "When Paused" or "Always", or it stands still as well.
- `reload_current_scene()` does not touch autoloads. Score and lives kept there stay; reset them yourself.
- One `AudioStreamPlayer` plays one sound at a time (`max_polyphony` is 1): the second shot cuts off the first.
- Other physics ticks per second change damping, and so the feel. Play again after it.
- Small fast bodies: `continuous_cd`, or a ray over the path of the step.
- `res://` cannot be written after export; saves go to `user://`. JSON turns every number into a float and every key
  into text. `.tres` saves and `get_var(true)` can bring code with them.
- Exported file names are case-sensitive, Windows is not: lower case for all. `.txt`, `.csv` and other files that are no
  resource for Godot are left out of the export unless the preset's filter names them (`.json` goes in). So start the
  exported game once and read such a file.
- `.uid` files belong in git and move with their script. `.godot/` does not belong there.
- A `.tscn` by hand: first `ext_resource`, then `sub_resource`, `node`, `connection`. The first node has no `parent`,
  its children have `parent="."`, deeper ones the path without the root's name. Leave `uid` and `unique_id` out rather
  than invent them. Then run the import and look for "Parse Error".
- Web export: GDScript only (no C# in Godot 4), Compatibility renderer only, no bus effects on sound by default. Without
  threads (the default) no special headers. Full screen and catching the mouse work only inside `_input()`.

## Unity: commands

```sh
Unity -batchmode -nographics -projectPath . -runTests -testPlatform PlayMode -testResults results.xml -logFile log.txt
Unity -batchmode -nographics -quit -projectPath . -executeMethod Build.Linux -logFile log.txt
```

- Never `-quit` together with `-runTests`: the editor leaves before the tests end. Read `results.xml`; no file means
  nothing ran, then search the log for `error CS`. Unity promises no fixed exit codes for tests.
- A project that is open in an editor cannot be opened a second time.
- For bots set `Time.captureFramerate = 60`: each frame then counts as 1/60 s, however long it takes.

## Unity: traps

- `GetKeyDown` and `WasPressedThisFrame` belong in `Update` (default setting). Keep the press in a field and use it up
  in `FixedUpdate`; if you ask for it there, presses get lost or count twice.
- See which input system is on (`activeInputHandler` in `ProjectSettings.asset`: 0 old, 1 new, 2 both) and use that one.
  With only the new one, every call of `UnityEngine.Input` throws. A new project takes the new one.
- `Time.timeScale = 0` stops `FixedUpdate` and `WaitForSeconds`. `Update` goes on, so the figure still shoots in a
  pause. Menus move with `unscaledDeltaTime`.
- Static fields and events outlive a new load of the scene. Since 6.6 they also outlive the stop of play in the editor
  by default. Reset them in a method marked
  `[RuntimeInitializeOnLoadMethod(RuntimeInitializeLoadType.SubsystemRegistration)]`.
- A ScriptableObject is no save: the built game cannot write it.
- Each asset travels with its `.meta` file, in git too. A lost one breaks every reference to the asset.
- Web build: `Task.Run`, `Task.Delay` and `HttpClient` hang the page for good. Use `Awaitable` and `UnityWebRequest`.
  `PlayerPrefs` holds 1 MB there.

## Unreal

- `.uasset` and `.umap` are binary: no editing as text, no merging. Without the editor only C++, config and `.uproject`
  can be changed. Blueprints that must follow your change go into the report by name.
- Tests: `UnrealEditor-Cmd Game.uproject -ExecCmds="Automation RunTest MyGame.Combat;Quit" -ReportExportPath=out` runs
  all tests whose name begins so. Then read the JSON in `out`; no JSON means nothing ran.

Sources: docs.godotengine.org/en/stable, docs.unity.com/en-us/engine/6000.7/manual,
dev.epicgames.com/documentation/en-us/unreal-engine/run-automation-tests-in-unreal-engine
