# RELEASE-016 — Clean-machine install receipt, hilo v0.4.1 (x86_64-linux)

Tick: warpfs-ops-2026-12-07-17-51-55 · 2026-12-07T18:01:03Z · actor warpfs-ops

Scope: the 2026-11-15T22:44:38Z retarget — receipt for the v0.4.1 asset (the
acceptance_criteria field still names v0.4.0; title and foreman_note carry the
retarget, and v0.4.0 receipts would certify an asset nobody installs).

## Clean machine definition

Two throwaway Docker containers pulled fresh for this tick, each never exposed
to any Hilo build, source tree, or Hilo state dir; both destroyed after the run:

- `warpfs-clean-receipt-1207`  — ubuntu:24.04 (noble), image digest
  sha256:168a88cc61bdd95c8f871e3903d4e0a525e340c2b28a70dadd6d1503ecc7c391, gh 2.45.0
- `warpfs-clean-receipt-1207b` — ubuntu:25.10 (questing), image digest
  sha256:7cc5e35f6567ee8c66d2abb4aab0fd866669e6207c237c3a8f0947a5c7f17092, gh 2.46.0

Only two mounts into each: the host gh config (read-only — auth for
`gh release download`; carries no build state) and a scratch output dir. No
Hilo binary, repo, or ~/.vfs was ever present in either container.

## Arm 1 — download the published asset (exit 0)

`gh release download v0.4.1 --repo gethilo/hilo --pattern 'hilo-0.4.1-x86_64-linux.tar.gz*' --clobber`
→ exit 0 on BOTH containers. Files landed:

- hilo-0.4.1-x86_64-linux.tar.gz — 32,735,042 bytes (matches the Release-object
  size recorded 2026-11-15T22:44:38Z)
- hilo-0.4.1-x86_64-linux.tar.gz.sha256 — 178 bytes (matches)

## Arm 2 — checksum: literal `sha256sum -c` is UNSATISFIABLE on a clean machine (finding R1)

The sidecar pins the release build host's absolute path:

```
$ sha256sum -c hilo-0.4.1-x86_64-linux.tar.gz.sha256          # ubuntu:24.04
/home/kara/.hermes/cache/scratch/warpfs-releng-2026-11-12-16-02-23/assets-v0.4.1/hilo-0.4.1-x86_64-linux.tar.gz: FAILED open or read
sha256sum: ... No such file or directory
sha256sum: WARNING: 1 listed file could not be read            # exit 1
```

Any fresh machine following the documented `sha256sum -c` gets this exact
failure. Direct digest comparison passes — computed on BOTH containers:

```
a96838c48a2dd772ab11eea1122589aa131d7d8679608d63ba26a1eeb531718c  hilo-0.4.1-x86_64-linux.tar.gz
```

byte-identical to the sidecar's hash field and to the digest recorded by
warpfs-ops-2026-11-14-22-23-50. Asset authenticity: PROVEN; sidecar portability:
BROKEN (fix belongs to the release process — emit a path-relative sidecar).

## Arm 3 — tarball census

`tar tzf` → exactly `README.md`, `LICENSE`, `hilo`. No dependency note ships.

## Arm 4 — runtime prerequisite: libfuse3.so.4 = fuse ≥ 3.17, NOT satisfied by Ubuntu 24.04 LTS (finding R2)

Binary needs `libfuse3.so.4` (ldd). On ubuntu:24.04, before any install:

```
$ ldd hilo
        libfuse3.so.4 => not found          # only missing lib; all else resolves
$ ./hilo --version
./hilo: error while loading shared libraries: libfuse3.so.4: cannot open shared object file: No such file or directory   # exit 127
```

Installing the LTS's own fuse3 package does NOT fix it — noble's
libfuse3-3 3.14.0-5build1 ships soname .so.3 only (dpkg -L lists
libfuse3.so.3.14.0 + libfuse3.so.3; ldconfig cache has no libfuse3.so.4), and
`./hilo --version` still exits 127 with the identical loader error:

```
$ apt-get install -y libfuse3-3    # exit 0
$ ./hilo --version                 # exit 127, same loader error
```

So the receipt's prerequisite sentence is sharper than "has fuse3": hilo 0.4.1
requires **libfuse3.so.4, i.e. fuse ≥ 3.17** (Debian trixie, Ubuntu ≥ 25.04).
Ubuntu 24.04 LTS — still the most widely deployed Ubuntu — cannot start the
released binary with its own packages at all. README/quickstart should name
this (relates to DF-WARPFS-175's cold-build gap: there is no published fallback
for noble users).

## Arm 5 — binary runs on a prerequisite-complete clean machine (exit 0)

ubuntu:25.10 + `apt-get install -y fuse3` (pulls libfuse3-4 3.17.4-1):

```
$ ldd hilo
        libfuse3.so.4 => /lib/x86_64-linux-gnu/libfuse3.so.4    # all libs resolved
$ ./hilo --version                                              # exit 0
hilo 0.4.1
build: v0.4.0-50-g4216c7f
built: 2026-11-12T18:40:55Z
```

Revision cross-check: build string `v0.4.0-50-g4216c7f` names commit 4216c7f —
the exact commit the v0.4.1 tag peels to (recorded 2026-11-15), an ancestor of
origin/master. Binary reports its published revision: PASS.

## Arm 6 — `hilo init` in an empty dir (exit 0)

```
$ hilo init                 # /tmp/emptyproj (3-file Python corpus, non-git)
warning: .git/ not found — skipping git hook installation
  Run 'git init' first, then 'hilo init' to enable hooks.
Initialized Hilo in /tmp/emptyproj          # exit 0
```

## Arm 7 — `hilo graph warm` on a small tree (exit 0)

```
$ hilo graph warm
parsing 3/3 files...
Discovered 2 edges across 2 files (1 languages)
Coverage: 3 files = 2 contribute edges + 0 package facades (__init__.py) + 1 no imports + 0 parse-miss + 0 unreadable + 0 unsupported extension    # exit 0
```

## Verdict

All acceptance arms pass on a clean machine WITH the stated prerequisite; the
receipt names the prerequisite precisely (libfuse3.so.4 / fuse ≥ 3.17) and
records the two findings: R1 non-portable checksum sidecar, R2 Ubuntu 24.04 LTS
cannot run the released binary (needs docs follow-up on README-5/quickstart
rows, and a noble-compat or build-from-source fallback decision for owners).

Host contrast: the control host (Ubuntu 26.04.1 LTS) ships
libfuse3.so.4 → libfuse3.so.3.18.2, consistent with Arms 4-5.

Provenance: raw probe captures live in
`~/.hermes/cache/scratch/warpfs-ops-2026-12-07-17-51-55/` (transient scratch);
the quoted blocks above are the durable copies. Containers were destroyed after
the run (`docker rm -f`, both gone). No service on any host was restarted; no
existing artifact was modified.
