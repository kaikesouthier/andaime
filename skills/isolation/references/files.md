# Archives, uploads and results from strangers

Parse in a process of its own, without network and secrets, with limits on memory and time from outside (`containers.md` has a systemd line for it). Checks in code do not cover what a library does before your check runs: a tar header or a compression dictionary can ask for gigabytes.

## Unpacking
Do not use `extractall`, `tar -x` or `unzip` on hostile archives outside the fence. Python's `filter="data"` helps, but its own manual says it is not enough, and in 2026 several advisories named ways around it (CVE-2026-7774, 11940, 19672 and more). It sets no limit on size. If you need only files, write only files:

```python
import pathlib, stat, tarfile, zipfile
MAX_ENTRIES, MAX_BYTES = 2_000, 200_000_000

def entries(src):                       # name, kind, reader
    if zipfile.is_zipfile(src):
        with zipfile.ZipFile(src) as z:
            for m in z.infolist():
                special = stat.S_IFMT(m.external_attr >> 16) not in (0, stat.S_IFREG, stat.S_IFDIR)
                kind = "other" if special else "dir" if m.is_dir() else "file"
                yield m.filename, kind, lambda m=m: z.open(m)
    else:
        with tarfile.open(src) as t:
            for m in t:
                kind = "file" if m.isreg() else "dir" if m.isdir() else "other"
                yield m.name, kind, lambda m=m: t.extractfile(m)

def unpack(src, dest):                  # on any error the caller deletes dest
    dest = pathlib.Path(dest)
    dest.mkdir(mode=0o700)              # fails if it exists: always a new folder
    total = 0
    for count, (name, kind, read) in enumerate(entries(src), 1):
        parts = [p for p in name.split("/") if p not in ("", ".")]
        if count > MAX_ENTRIES:
            raise ValueError("too many entries")
        if name[:1] == "/" or ".." in parts or set(name) & set("\\:") or not name.isprintable():
            raise ValueError(f"bad name {name!r}")
        if kind == "other":
            raise ValueError(f"link or device {name!r}")
        if kind == "dir":
            continue                    # empty folders are dropped
        path = dest.joinpath(*parts)
        path.parent.mkdir(parents=True, exist_ok=True)
        with read() as f, open(path, "xb") as out:   # "x": the same name twice fails
            while chunk := f.read(65536):
                total += len(chunk)     # what comes out, not what the header says
                if total > MAX_BYTES:
                    raise ValueError("too large when unpacked")
                out.write(chunk)
```
- Source archives often hold harmless links. Then skip links and list them for the user, instead of refusing the whole archive. Do not create them.
- An archive inside the archive counts against the same total, and stop at a fixed depth.
- Never run `python -m tarfile`, `git` or a build tool with the unpacked folder as current directory: files in it are picked up as modules, settings and hooks.

Tests, built in the test itself with small limits: `../x`, `a/../../x`, `/etc/x`, a link `l -> /etc` followed by `l/x`, a hard link, a pipe, the same name twice, 5 MB of zeros with a limit of 1 MB, 60 entries with a limit of 50, and one good archive. After each bad one nothing exists outside the folder and the folder is gone.

## Reading a result out of the sandbox
```python
import os, stat
def read_result(folder, name, limit):   # folder and name are yours, the content is not
    d = os.open(folder, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        f = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=d)
    finally:
        os.close(d)
    try:
        if not stat.S_ISREG(os.fstat(f).st_mode):
            raise ValueError("not a regular file")
        data = b""
        while len(data) <= limit and (chunk := os.read(f, 65536)):
            data += chunk
    finally:
        os.close(f)
    if len(data) > limit:
        raise ValueError("result too large")
    return data
```
`O_NOFOLLOW` guards only the last part of a path. Open deeper folders one by one in the same way with `dir_fd`. A check with `islink` or `realpath` before a normal `open` can be overtaken while the guest still runs.

## Kinds of files
| File | What it tries | What to do |
|---|---|---|
| any | another format behind the name | allow a short list of formats and force the parser to it; the suffix proves nothing |
| images | small file, 20,000 x 20,000 pixels | Pillow: `Image.open(f, formats=["PNG", "JPEG"])`. `MAX_IMAGE_PIXELS` only warns; the error comes at twice the value. Compare `im.size` with your limit before anything decodes |
| ImageMagick | scripts, URLs, other files through formats | its default policy is open. Install the `websafe` policy, look with `magick -list policy`, name the format: `png:in.png` |
| video, audio | playlists that open files and addresses | ffmpeg allows all protocols by default: `-protocol_whitelist file -f mp4` before `-i`, with the format you expect. A playlist may still name local files, so the fence holds none worth reading |
| XML, also inside docx and svg | entities that read files or grow | refuse any document with a DOCTYPE. lxml: `resolve_entities=False`. Python's own parser needs Expat 2.7.2 or later (`pyexpat.EXPAT_VERSION`) |
| web page in a browser | addresses in your network, `file://` | Playwright starts Chromium without its sandbox: set `chromiumSandbox: true` and run it as a normal user. Shut the internal network from outside |
| templates from users | reach the objects of your program, print without end | Jinja: `SandboxedEnvironment`, with plain data only and limits on time and memory. Its makers say that the sandbox alone is not enough |
| git repository | settings and hooks that run commands | cloning from a URL with a current git is fine. A `.git` that came in an archive: first `git clone --no-local old new`, then work in `new` |
| npm, pip | code that runs at install | `npm ci --ignore-scripts`, `pip install --only-binary :all:`. The package's code still runs when it is used: same fence |
| pickle, model files | code that runs at load | refuse; take JSON or safetensors |

Sources: docs.python.org/3/library/tarfile.html and xml.html, github.com/psf/advisory-database, pillow.readthedocs.io, imagemagick.org/security-policy, ffmpeg.org/ffmpeg-protocols.html, playwright.dev/docs/docker, git-scm.com/docs/gitsecurityboundary, lxml.de/FAQ.html, jinja.palletsprojects.com/en/stable/sandbox.
