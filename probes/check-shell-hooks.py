"""Exercise real direnv transitions in disposable interactive shells, without a TTY."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[1]


def check(home, shell):
    project = home / "project's files"
    (project / "sub directory").mkdir(parents=True)
    config = home / ".config"
    library = config / "direnv/lib"
    library.mkdir(parents=True)
    shutil.copy(ROOT / "integrations/direnv/capos.sh", library)
    private = config / "capos"
    private.mkdir(mode=0o700)
    cli = home / ".local/bin/capos"
    cli.parent.mkdir(parents=True)
    cli.symlink_to(Path(sys.argv[1]).resolve(strict=True))
    env = dict(HOME=str(home), PATH=os.environ["PATH"], XDG_CONFIG_HOME=str(config),
               XDG_DATA_HOME=str(home / ".local/share"), TERM="xterm-256color",
               PROJECT=str(project), HOOK=str(ROOT / f"integrations/capos.{shell}"))
    (private / "catalog.toml").write_text("[shell.dev]\nauto_enter = true\n")

    def run(*args, cwd=project, success=True):
        return subprocess.run(args, cwd=cwd, env=env, capture_output=True,
                              timeout=15, check=success, text=True)

    if shell == "zsh":
        init = 'eval "$(direnv hook zsh)"; source "$HOOK"'
        prompt = 'for fn in $precmd_functions; do "$fn"; done'
        args = ["zsh", "-fic"]
    else:
        init = 'direnv hook fish | source; source "$HOOK"'
        prompt = "emit fish_prompt"
        args = ["fish", "--no-config", "-ic"]

    for auto in (False, True):
        request = f"[shell]\nprofile = 'dev'\nauto_enter = {str(auto).lower()}\n"
        (project / "capos.toml").write_text(request)
        (project / ".envrc").write_text(f'use capos "{request.rstrip()}"\n')
        plan = run(cli, "plan").stdout
        run(cli, "approve", "--fingerprint", plan.split()[-1])
        run("direnv", "allow")
        run("bash", "-c", 'eval "$(direnv export bash)"; if [[ -n "$DIRENV_REQUIRED" ]]; then direnv allow; fi')
        # With no TTY (or no fish bundle) the real capos command must fail
        # before staging a copy. The remaining host command must never run.
        for cwd, action in [(home, 'cd "$PROJECT/sub directory" &&'), (project, prompt + ";")]:
            result = run(*args, f"{init}; {action} echo continued", cwd=cwd, success=False)
            assert "capOS activation failed" not in result.stderr, result
            if auto:
                reason = "requires a terminal" if shell == "zsh" else "bin/fish"
                assert result.returncode == 2 and reason in result.stderr, result
                assert "continued" not in result.stdout, result
            else:
                assert result.returncode == 0 and "continued" in result.stdout, result
    # Change only the catalog so direnv still allows the project's request.
    with (private / "catalog.toml").open("a") as catalog:
        catalog.write("# changed after approval\n")
    result = run("direnv", "export", shell, success=False)
    assert "approval is stale" in result.stderr, result
    assert "WARNING: capOS activation failed" in result.stderr, result
    assert "outside the sandbox" in result.stderr, result
    assert "CAPOS_SHELL_ACTIVATION" not in result.stdout, result
    print(f"{shell} hooks passed")


if __name__ == "__main__":
    for name in sys.argv[2:] or ["zsh", "fish"]:
        with tempfile.TemporaryDirectory() as tmp:
            check(Path(tmp), name)
