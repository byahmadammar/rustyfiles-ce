# Contributing to RustyFiles Community Enhanced

Thank you for your interest in reviewing or contributing to **RustyFiles Community Enhanced (`rustyfiles-ce`)**, an independent, unofficial community fork of [`gelenmedya/rustyfiles`](https://github.com/gelenmedya/rustyfiles) under the [MIT License](LICENSE).

---

## Core Engineering Principles

1. **Data Integrity & Least Privilege Over Cosmetic Features**
   - File operations (`copy`, `move`, `replace`, `recycle`, `undo`, archive extraction) must never trade away data safety for synthetic benchmark speed.
   - Standard-user execution (`Least Privilege`) is mandatory; features that mutate HKCU shell defaults, bind network ports, or request elevation must remain **disabled by default** and cleanly reversible.
2. **Isolated Sandbox Verification Only**
   - Never run filesystem/Registry integration tests directly against a personal Windows user profile.
   - Compile test binaries with `--no-run --locked` and execute all regression suites inside an offline **Windows Sandbox** (`Networking=Disable`, `ClipboardRedirection=Disable`, `ReadOnly=true` input mount) using synthetic test datasets only.
3. **Supply-Chain & License Discipline**
   - Do not add dependencies casually or run blanket `cargo update`.
   - Every dependency change must preserve permissive license compatibility with `MIT`, update `THIRD_PARTY_NOTICES.md` verbatim notices, and build cleanly with `--locked`.
   - Never bundle `Everything.exe`, `Everything*.dll`, `Everything.db`, or non-MIT artifacts into the repository or release packages.
4. **Upstream Respect & Attribution**
   - Preserve original MIT copyright headers attributing **Özer Güzel (`gelenmedya`)**.
   - Keep general bug fixes small, atomic, and well-tested so broadly applicable fixes can also be proposed upstream cleanly.

---

## Pull Request Checklist

- [ ] Code compiles cleanly with `cargo check --locked` and `cargo clippy --locked` with zero broken tests.
- [ ] Focused regression test added for every bug fix or security boundary change.
- [ ] Verified inside an isolated **Windows Sandbox** session with synthetic English, Arabic/RTL, and Unicode filenames.
- [ ] Zero personal host paths, usernames, machine names, tokens, or secrets committed in source, tests, or documentation.
