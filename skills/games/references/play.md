# Play it yourself

Open this before you hand in a change to play, levels or numbers. You cannot feel whether a game is fun. You can show
that it can be finished, that care is rewarded, and what the player sees.

## 1. Open a window into the game

Put one read-only call into the test build:
`window.game = { state: () => ({ over, level, score, lives, x, y, enemies }) }`. `over` is `null`, `"won"` or `"lost"`.
A game with online scores does not carry it in the release. If the rules stand in their own module, play that module
without a browser first: a thousand rounds take seconds. pygame and SDL run without a screen with
`SDL_VIDEODRIVER=dummy SDL_AUDIODRIVER=dummy` (SDL3: `SDL_VIDEO_DRIVER`, `SDL_AUDIO_DRIVER`), and
`pygame.image.save(screen, "a.png")` still gives the picture.

## 2. Let players play (browser)

The test holds the clock, so the same seed and the same keys give the same round every time. Tried with Playwright 1.58
for Python; in JavaScript the calls are `runFor` and `pauseAt`, with milliseconds in `pauseAt`.

```python
import random
from playwright.sync_api import sync_playwright

def play(browser, url, player, seconds, seed=7, shots=(), frame=16):   # frame: ms per picture
    page, errors, rnd = browser.new_page(), [], random.Random(seed)
    page.on("pageerror", lambda e: errors.append(str(e)))
    page.on("console", lambda m: errors.append(m.text) if m.type == "error" else None)
    page.add_init_script(f"""let a = {seed}; Math.random = () => {{
        a = a + 0x6D2B79F5 | 0; let t = Math.imul(a ^ a >>> 15, 1 | a);
        t = t + Math.imul(t ^ t >>> 7, 61 | t) ^ t; return ((t ^ t >>> 14) >>> 0) / 4294967296; }}""")
    page.clock.install(time=0)
    page.add_init_script(f"""window.requestAnimationFrame =
        f => setTimeout(() => f(performance.now()), {frame}); window.cancelAnimationFrame = clearTimeout""")
    page.clock.pause_at(1)                 # seconds; from here only run_for moves the game
    page.goto(url)
    page.keyboard.press("Enter")           # whatever leaves the start screen
    held = set()
    for tenth in range(seconds * 10):
        want = player(tenth, page, rnd)    # the keys this player holds now
        for k in held - want: page.keyboard.up(k)
        for k in want - held: page.keyboard.down(k)
        held = want
        page.clock.run_for(100)            # milliseconds of play
        if tenth in shots: page.screenshot(path=f"{player.__name__}-{tenth}.png")
        state = page.evaluate("game.state()")
        if state["over"]: break
    page.close()
    return tenth / 10, state, errors

def idle(t, page, rnd): return set()
def masher(t, page, rnd): return {k for k in ("ArrowLeft", "ArrowRight", "Space") if rnd.random() < 0.5}
```

- All chance comes from the seed, the player's too. Otherwise a round that failed cannot be played again.
- `frame=33`, `16` and `7` stand for 30, 60 and 144 pictures a second. Keep whole numbers and the two lines after
  `install`: without them the frames hang on how fast the page loaded, and equal seeds end differently.
- A page with modules or `fetch` does not run from `file://`. Start a local server for it and stop it afterwards.
- If the game cannot be played by keys (mouse, touch), use `page.mouse` in the same loop.
- For an engine see "Let a bot play" in `references/engines.md`.

## 3. Which players

| Player | What it does | A healthy game shows | If not |
|---|---|---|---|
| idle | nothing | loses, where danger is promised | the danger never reaches the player |
| masher | random keys | dies early, rarely ends level 1 | hits do not count, or skill does not matter |
| one trick | the one strongest action, always | falls behind a player who chooses | the other choices are decoration |
| simple rule | to the nearest goal, away from the nearest danger | ends the first levels, fails later | too hard at the start, or no rise at all |
| recorded run | keys that once won | still wins | your change broke the level |

Not every line fits every game. A puzzle has no idle loss, a story has no trick. Say which players you left out.

## 4. Can it be finished

- **Puzzle on a grid:** search breadth first over the states with the game's own `step`. That gives the shortest
  solution; if it is far shorter than planned, the puzzle has a hole. Generated levels run through this before a player
  sees them. Too many states? Then keep one recorded solution for each level and play it.
- **Jumps:** height is v^2 / (2g), time in the air 2v / g, width that time multiplied by the running speed. With v 200
  and g 500 the formula says 40, a game at 60 steps a second reaches 38.3. So measure in the game, and build ordinary
  gaps at 80% of the measured width at most. List each gap and ledge against that number.
- **Dead ends:** a key spent on the wrong door, a pit without a way out, a box in a corner. Either it cannot happen, or
  "again" is one key away on the same screen.
- **Edges of the count:** last level, score above the width of its field, zero lives with a hit in the same step as the
  goal. Decide who wins that step and test it.

## 5. Balance

Play 200 rounds or more for each player with seeds 1 to 200, before and after the change, and put it in a table: share
won, middle length of a round, where rounds end, what was bought or picked. Between two sets of 200 rounds a share near
one half differs by up to 10 points by chance alone. That many rounds need the rules module or an engine with fixed
frames. Through a browser (about three times as fast as life) take 20, and believe only large differences.

- One change at a time, and the same seeds on both sides.
- A level where far more rounds end than in its neighbours is a wall. After the first levels, one where no round ends is
  padding.
- Take each weapon or upgrade away once. If nothing changes it is decoration; if everything falls apart it is the only
  real choice.
- Money: what a round brings in against what the next thing costs. Watch for the point after which nothing is worth
  buying, and for a loop that makes money without risk.
- A bot is not a person. It reacts at once and never gets tired. Give it a delay of about 0.2 s and call the numbers a
  comparison, not a forecast.

## 6. Look at the pictures

Start screen, first ten seconds, the fullest moment, pause, loss, win. For each: where is the player, what is dangerous,
what do I do next? If you cannot answer from the picture, a newcomer cannot either. The first danger comes after the
control it needs was shown and used once in a safe place.

## 7. In the report

What each player did (seconds, result), which levels have a proven run, the pictures, and what nobody has judged: feel,
sound, humour, and whether it is fun. Name one thing a person should try for five minutes.
