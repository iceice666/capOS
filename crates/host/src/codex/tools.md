The capOS sandbox provides the approved devShell tools on PATH.
Run Cargo and just directly, even if project instructions start with `nix develop`.
Nix can parse files and evaluate local expressions.
The host daemon, downloads and `nix develop` are unavailable.
Git HEAD is the filtered project snapshot from session start. Use `git diff`
and `git status` to inspect local changes. Host history and remotes are private.
Cargo writes build artifacts under `$CARGO_TARGET_DIR` outside the project copy.
