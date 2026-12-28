# The image agents' commands and the merge gate's checks run in. This file is part of the
# andaime binary: each worker builds the image by itself, as andaime-sandbox:<version>-<hash of
# this file and chromium-policy.json>, and never pulls it. deploy/build-sandbox-image.sh builds
# the same by hand. A change here gives a new name, so every worker builds it after its update.
#
# A worker runs one long-lived container per agent (or gate checkout) from it: as the user that
# owns the folder it works in (never root), with every capability dropped, no new privileges and
# a read-only root file system. At run time only /work (that folder) and /tmp can be written.
#
# What every project needs is installed here. What one project needs it declares in its
# repository (mise.toml, .tool-versions, go.mod, Aptfile and the like): the worker installs
# language tools with the mise below into a store that sandboxes mount read-only, and Debian
# packages into an image derived from this one.
#
# On the `proxy` network the container has no network; socat, run as the
# container's own process, relays 127.0.0.1:3128 to the worker's egress proxy, which
# HTTP_PROXY and HTTPS_PROXY name.
#
# The web tools run here too, as uid 65533 (not the agent's user, so a page that took the
# browser over cannot touch the agent's files): `web_fetch` through curl, `browse` through
# Debian's Chromium on an Xvfb screen, driven over the DevTools protocol on a pipe. Chromium runs
# with --no-sandbox: its own sandbox needs user namespaces or a setuid helper, which Docker's
# default seccomp profile and no-new-privileges refuse; this container is the sandbox. Fonts:
# Latin, Greek, Cyrillic and emoji (no CJK fonts: such pages still read as text, but their
# screenshots show boxes).
FROM debian:trixie-slim

ARG DEBIAN_FRONTEND=noninteractive
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      bash \
      build-essential \
      ca-certificates \
      chromium \
      curl \
      fluxbox \
      fonts-dejavu-core \
      fonts-liberation \
      fonts-noto-color-emoji \
      git \
      openssh-client \
      pkg-config \
      procps \
      python3 \
      python3-pip \
      python3-pytest \
      python3-venv \
      python-is-python3 \
      socat \
      unzip \
      xvfb \
      xz-utils \
 && rm -rf /var/lib/apt/lists/*
# Base runtime contract: git, bash, ssh (tests that make a real server go into it), a C toolchain, Python 3 with the `python` alias and both
# stdlib `unittest` and `pytest` available. Projects declare additional needs themselves.

# mise installs the language tools projects declare. One pinned release, checked against the
# SHA-256 its authors published for it.
ARG MISE_VERSION=2026.12.15
RUN set -eu; \
    case "$(dpkg --print-architecture)" in \
      amd64) arch=x64; sum=96391ec0da41ec9409ca52f0c17bd795e4264f2af30dc344b6f8e42a73ce2aaf ;; \
      arm64) arch=arm64; sum=68f90063da148510d6c396ad01b20686d7b5794cb88e117185684760be54a530 ;; \
      *) echo "mise has no build for $(dpkg --print-architecture)" >&2; exit 1 ;; \
    esac; \
    curl --proto '=https' --tlsv1.2 --fail --silent --show-error --location --retry 3 --output /tmp/mise.tar.xz \
      "https://github.com/jdx/mise/releases/download/v${MISE_VERSION}/mise-v${MISE_VERSION}-linux-${arch}.tar.xz"; \
    echo "$sum  /tmp/mise.tar.xz" | sha256sum --check --quiet; \
    tar --extract --xz --file /tmp/mise.tar.xz --directory /usr/local/bin --strip-components 2 --no-same-owner \
      mise/bin/mise; \
    rm /tmp/mise.tar.xz; \
    HOME=/tmp/mise-check mise --version; \
    rm -rf /tmp/mise-check

# The browser's managed policy: cookies are allowed for the visit (bot checks set clearance and
# session cookies; each call still starts from an empty profile that is deleted at its end, so
# nothing outlives the call), and there are no passwords, autofill, downloads, sign-in or sync,
# and nothing is asked of the user.
COPY chromium-policy.json /etc/chromium/policies/managed/andaime.json

# A non-root user with uid 1000. The worker runs commands as the owner of the agent's folder
# (`docker exec --user`), whichever uid that is; this one is there for when it is 1000. Its home
# is /tmp here too, for programs that ask the user database instead of HOME (Java does).
RUN chmod 0644 /etc/chromium/policies/managed/andaime.json \
 && useradd --no-create-home --home-dir /tmp --uid 1000 --user-group --shell /bin/bash agent \
 && useradd --no-create-home --home-dir /tmp --uid 65533 --user-group --shell /usr/sbin/nologin andaime-web

# HOME is in /tmp, which is writable; the rest of the root file system is not. `pip install
# --user` then works without touching the system's Python.
ENV HOME=/tmp \
    LANG=C.UTF-8 \
    PIP_BREAK_SYSTEM_PACKAGES=1 \
    PIP_NO_CACHE_DIR=1 \
    PYTHONDONTWRITEBYTECODE=1

# A project's own browser tests (Karma, Puppeteer and others) find the Chromium above instead of
# downloading one.
ENV CHROME_BIN=/usr/bin/chromium \
    CHROME_PATH=/usr/bin/chromium \
    PUPPETEER_EXECUTABLE_PATH=/usr/bin/chromium \
    PUPPETEER_SKIP_DOWNLOAD=true

# Tells the worker the image works with a read-only root file system, and has the relay the
# `proxy` network needs.
LABEL andaime.sandbox.read-only-root="true" \
      andaime.sandbox.egress-relay="socat" \
      andaime.sandbox.browser="chromium" \
      org.opencontainers.image.title="andaime-sandbox" \
      org.opencontainers.image.description="Where Andaime agents run their commands"

USER 1000:1000
WORKDIR /work
CMD ["sleep", "infinity"]
