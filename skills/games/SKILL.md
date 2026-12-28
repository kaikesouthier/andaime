---
name: games
description: Making and changing games. For loop, input, feel, levels, balance, saves, multiplayer, assets and shaders in Godot, Unity, Unreal or a browser.
metadata:
  for: "*.gd *.tscn *.unity *.uproject *.wgsl *.glsl *.hlsl"
---
# Games

Done means: somebody played it from the start screen to a win, to a loss and into a second round, in the form the player
gets. That somebody is you; `references/play.md` says how, with a script and pictures. For one shader, sound or number
play only the part where it shows.

## A new game, in this order

1. **Write four lines first:** what the player does each second, what stands in the way, how it is won, how it is lost.
   An endless game has a count instead of a win. A toy or a story may have no loss; then say so.
2. **Close the circle with plain boxes and one level:** start, play, end, result, again. Content comes after that, looks
   come last.
3. **Rules apart from screen, sound and clock:** `step(state, input, dt)` and a random generator with a seed that is
   passed in. A test then plays a thousand rounds in seconds. Where an engine moves the bodies, do this for damage,
   score, waves and prices. Sparks and shaking get their own generator, or an effect changes the round.

In an existing game keep the engine version, the structure, the units and every number the task does not name. If it
counts in frames, that stays too: levels, saves and recordings hang on it.

## Faults that come back

- **Speed hangs on the screen.** Move in fixed steps. An engine has them (`_physics_process`, `FixedUpdate`). In your
  own loop take 1/60 s, keep the rest of the time for the next frame, and let one frame catch up 0.25 s at most. A share
  per frame (`x += (goal - x) * 0.1`) has the same fault; use `1 - exp(-k * dt)`. See it: the same keys for 2 s at 30,
  60 and 144 frames a second end within one frame of each other. A game without movement needs none of this.
- **Presses get lost, keys stick.** Store a press until a step has used it. Losing the window or opening a menu lets go
  of all keys. The keyboard's own repeat is no input. See it: down and up within one frame still jumps; hold right,
  leave the window, let go, come back: the figure stands.
- **Round two differs from round one.** Speed, score, timers, enemies or listeners stay. The first start and "again" use
  the same function that builds all state; only records stay. See it: three rounds in a row, the same count of objects
  after each start.
- **Pause is half a pause.** Timers, sounds or waves run on, or the pause menu stands still too. See it: pause just
  before a wave comes, wait 10 s.
- **It cannot be won, or not lost.** Every level has a run that finishes it: from a solver, a bot or recorded keys. Play
  it again after each change of speed, jump or level. Then stand still: if the game promises danger, you lose.
- **Fast things pass through thin ones.** 1,200 pixels a second are 20 in one step of 1/60 s. Test the whole path, not
  the end point.
- **Nothing answers.** Each action, hit, pick-up and loss shows and sounds at once, and each differs. The player sees
  what killed them. In a jumping game start with 0.1 s of grace: a jump just after the edge, a press just before
  landing.
- **It was never looked at.** Pictures of start, play, the fullest moment, pause, loss and win, in the smallest and the
  widest window. Can you read the score? Does anything cover the play?
- **Test aids stayed in:** a fixed seed, a start in level 5, endless lives, a key that wins. Search the diff for them.

A new game has a volume switch and one for shaking. Nothing flashes more than three times in a second (WCAG 2.3.1).

## Saves

Each save carries a version number. Write a second file and rename it over the first; save at fixed points, not in each
frame. A damaged file is set aside and the player is told; never write an empty save over it. Read saves as plain data,
never in a format that can carry code. See it: load a save of the last version, then one cut in half.

## Numbers

Speeds, lives, prices and waves stand in one place, with their unit. Change one and compare many rounds before and after
(`references/play.md`).

## Frame time

Measure the fullest moment of the built game, and give the middle and the worst of 600 frames, not the average rate.
Things that come by the hundred are used again, not made anew. A sandbox without a graphics card cannot tell the drawing
time: give step time, objects and draw calls, and say what is not measured. For the search itself open `performance`.

## Work of others

One line in a credits file for each picture, sound, model and font you did not make: address, author, licence, changed
or not. No licence found means not usable. NonCommercial does not fit a game that is sold or shows adverts. ShareAlike
and GPL: ask first. If art is missing, draw shapes in code and call them stand-ins. How a known game is played is free
of copyright; its figures, music and pictures are not, and its name can be a trade mark. Steam asks which pictures,
sounds and texts a model made (2026).

## More

- `references/play.md`: before you hand in any change to play, levels or numbers.
- `references/browser.md`: a game on a web page, or a WGSL or GLSL shader.
- `references/engines.md`: a Godot, Unity or Unreal project: commands without a window, files that break, traps in the
  order of calls.
- `references/multiplayer.md`: two or more players over a network, or a list of scores online.
