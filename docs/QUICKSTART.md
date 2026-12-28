# Quick start

From nothing to a first small project, on **one** Linux machine. There are two ways:

- [**Without paying**](#without-paying): a pretend model provider answers from a script. Nothing is installed,
  nothing leaves the machine. It shows how work goes through Andaime, not how well a model builds.
- [**With a real model**](#with-a-real-model): a controller and a worker as services, agents in containers, and a
  small product of your own. This costs what your model provider asks for.

Words you will meet: the **controller** is the program that holds your projects and the panel. A **worker** is the
program that runs the agents' commands. The **panel** is the web page you watch it all in. An **agent** is a model
that works on one task with tools. A **provider** is the service that runs the model.

## Build Andaime

Most of the time goes into step 3, more on a small machine. There you can also take the finished program instead.

1. Install the tools. On Debian or Ubuntu:

   ```sh
   sudo apt-get update
   sudo apt-get install -y git curl build-essential cmake python3
   ```

2. Install Rust 1.89 or newer from [rustup.rs](https://rustup.rs), then open a new terminal. `cargo --version` must
   answer.

3. Get the source and build it:

   ```sh
   git clone https://github.com/kaikesouthier/andaime
   cd andaime
   cargo build --release
   ```

   Or take the finished program (Debian 12, Ubuntu 24.04 or newer, on x86-64). Then Rust, the C compiler and CMake are
   not needed. In place of the last line:

   ```sh
   mkdir -p target/release
   curl -fL https://github.com/kaikesouthier/andaime/releases/latest/download/andaime-x86_64-linux.tar.gz | tar -xz -C target/release
   ```

4. Look whether it works:

   ```sh
   target/release/andaime --version
   ```

   It answers `andaime 0.1.0` and, in brackets, that this build has no number.

Stay in this folder. All commands below are typed here.

## Without paying

```sh
bash examples/tryout/run.sh
```

It starts three programs as your own user: the pretend provider, a controller and a worker. They use the ports
8099, 7300 and 7301, on this machine's own address only. After some seconds it prints an address and an **owner
token**, a long word that lets you in.

1. Open `http://127.0.0.1:7300` in a browser on the same machine. If the machine is somewhere else, forward the
   port first, from your own computer: `ssh -L 7300:127.0.0.1:7300 you@the-machine`.
2. Choose **Sign in with owner token** and paste the token.
3. Watch. On **Overview** you see what goes on now, on **Agents** the two builders and what they type, on **Tasks
   and merge gate** the two tasks and how each is checked before it lands. Some requests fail on purpose; the
   agents go on by themselves.
4. When the Overview says "Done", look at a file that was made. The script printed the command:

   ```sh
   git --git-dir ~/andaime-try/controller/repos/linkshort.git show main:codes.py
   ```

5. Press Ctrl-C in the terminal. It stops all three programs, which can take most of a minute.

To remove it, delete the folder:

```sh
rm -rf ~/andaime-try
```

If something is odd, the three programs write to `provider.log`, `controller.log` and `worker.log` in that folder.

## With a real model

You need:

- **A machine you can give away.** Debian or Ubuntu with systemd and `sudo`. Take a virtual machine that holds
  nothing else of value: the worker may use Docker, and who may use Docker is as good as root there. As a start we
  would take 4 cores, 16 GB of memory and 80 GB of disk.
- **A model provider** that speaks the OpenAI chat API with streaming and tool calls, a key for it, the exact name of
  a model, and its prices. [Providers](PROVIDERS.md) says what a model must be able to do.
- **Some money at that provider**, and an idea of how much you want to spend in a day.

### 1. Set it up

One command installs the controller and a worker, both on this machine:

```sh
sudo deploy/install.sh
```

It asks for the address of your provider's API, the exact name of the model, your key (it is not shown while you
type), what a million tokens cost, and the most you want to spend in a day. Then it works for a minute or two and ends
with "Andaime runs."

It also puts one short question to your model. If it says that the model did not answer as it should, read the reason
beside it, correct `/etc/andaime/andaime.toml` or the key in `/etc/andaime/providers.env`, and restart the controller
with `sudo systemctl restart andaime-controller`.

The daily limit counts with the prices you typed. If they are wrong, so is the limit. Set a limit at your provider too,
if it has one.

<details>
<summary><b>What it did, and where</b></summary>

| What | Where |
|---|---|
| The program | `/usr/local/bin/andaime` |
| Your answers, as settings with a line that explains each | `/etc/andaime/andaime.toml` |
| Your provider's key, for root and the controller only | `/etc/andaime/providers.env` |
| The controller: a service and a system user, both named `andaime-controller` | its data in `/var/lib/andaime` |
| The worker: a service and a system user, both named `andaime-worker` | `/var/lib/andaime-worker`, `/var/lib/andaime-workspace` |
| git, curl, Python with pytest, and Docker, where they were missing | as Debian or Ubuntu packages |
| 16 GB of swap, if the machine had none and at least 60 GB free | `/swapfile` |

- The panel (port 7300) and the port for workers (7301) listen on this machine's own address only.
- Each agent gets a container of its own, with at most 4 GB of memory.
- At most 8 requests to your model run at the same time.
- The panel warns at 70 % of your daily limit. At the limit, all requests wait for the next day (UTC).

`sudo deploy/install.sh --help` lists what you can choose beforehand, such as `--no-worker`. If you run the command
again, it keeps every setting and installs the newer program: that is how you [update](GUIDE.md#updates). To do all of
it yourself, see [Setting it up by hand](GUIDE.md#setting-it-up-by-hand).

</details>

### 2. Sign in

This prints the owner token. Treat it like a password: who has it may do everything.

```sh
sudo -u andaime-controller andaime owner-token
```

Open `http://127.0.0.1:7300` on this machine, or forward the port from your own computer with
`ssh -L 7300:127.0.0.1:7300 you@the-machine`. Choose **Sign in with owner token** and paste it. The panel says that
there are no projects yet.

The worker is still busy: it builds the image that agents' containers are made from. That takes some minutes, once, and
needs the internet. You can go on meanwhile. When it is done, the page **Fleet** says **agent sandboxes** beside your
worker.

### 3. Write a brief

A brief says what you want in plain words: what it is, who uses it, what they can do, and what it must not do. A small
one, for a first try. Copy it:

```markdown
# Notes

A command-line program that keeps short notes in one file. It is for me, on Linux, in a terminal.

## What I can do

- `notes add "buy milk"` keeps a note and prints its number.
- `notes list` prints all notes, the oldest first, each with its number and its date.
- `notes find milk` prints the notes that contain a word. Upper and lower case do not matter.
- `notes remove 3` removes note 3. If there is no such note, it says so and ends with code 1.
- Notes are still there after I close the terminal.

## How it is made

- Python 3, nothing but its standard library. One file, `notes.py`, that I can start with `python3 notes.py`.
- Notes are in `~/.notes.json`, or in the file that the variable `NOTES_FILE` names.
- A README with an example for each command.

## Not wanted

No accounts, no network, no colors, no settings file.
```

### 4. Make the project, with a small team

Press **New project** in the panel and fill in:

- **Name**: `Notes`. The project id fills itself in.
- **Brief**: paste the text above, or choose a file.
- **Agents**: `6`. Exactly so many then work on it: one finds things out, one plans, four build.

Then press **Create and start**.

Say a number under 20 for anything small. From 20 on, a project begins with research and plans, and grows to 128 agents
while there is work. That is made for a big product, and it costs accordingly.
[How many agents](GUIDE.md#how-many-agents) says more.

### 5. Watch, and answer

The panel shows the new project. In this order you see:

1. **Reading your brief**: an agent makes the list of goals from it.
2. The goals, on the Overview, none of them working yet. For each, somebody writes a test.
3. Builders at work, on **Agents**. Click one to read along. The panel counts a few more than six:
   those who hand out the work, review it and look after the others come with every project.
4. Changes in the merge gate, on **Tasks and merge gate**.
5. Goals that turn to **Works**.

If something is yours to decide, it stands under **Needs you** with buttons. Nothing else waits for you.

You can stop at any time: **Pause run** on the Overview lets nobody start anything new. **Providers and limits** shows
what the day has cost so far.

### 6. Take the result

The finished code is on the branch `main` of a git repository on the controller. This copies it into the folder
`notes`:

```sh
sudo -u andaime-controller git -C /var/lib/andaime/repos/notes.git bundle create - main > notes.bundle
git clone --branch main notes.bundle notes
```

Read it before you run it. Models wrote it, and tests do not find everything.

## Stop it, start it, remove it

Stop, and start again later where it was:

```sh
sudo systemctl stop andaime-worker andaime-controller     # takes up to a minute
sudo systemctl start andaime-controller andaime-worker
```

Remove everything. **This deletes your projects and their code**, so take what you want to keep first:

```sh
sudo systemctl disable --now andaime-worker andaime-controller
sudo rm /etc/systemd/system/andaime-worker.service /etc/systemd/system/andaime-controller.service \
  /etc/systemd/system/andaime.slice
sudo systemctl daemon-reload

sudo docker ps --all --quiet --filter label=andaime.worker | xargs --no-run-if-empty sudo docker rm --force
sudo docker image ls --quiet --filter label=org.opencontainers.image.title=andaime-sandbox | sort --unique |
  xargs --no-run-if-empty sudo docker image rm --force

sudo rm -rf /var/lib/andaime /var/lib/andaime-worker /var/lib/andaime-workspace /etc/andaime /usr/local/bin/andaime
sudo userdel andaime-controller
sudo userdel andaime-worker
```

Docker, git and Python stay. So does the swap file, if the script made one: `sudo swapoff /swapfile`, then delete the
file and its line in `/etc/fstab`.

## Next

- [Guide](GUIDE.md): a good brief, more machines, limits, people, backups, and what to do when something is stuck
- [How it works](HOW_IT_WORKS.md): why it is built this way
- [Providers](PROVIDERS.md): measure yours before you give it many agents
