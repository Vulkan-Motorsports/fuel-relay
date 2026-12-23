#!/bin/sh
# Fails if the git index contains Python files, dependencies or invocations.
# Run by .githooks/pre-commit and by CI. Documentation may mention Python.
set -u
cd "$(git rev-parse --show-toplevel)" || exit 2

failed=0
report() {
    [ -z "$2" ] && return
    printf 'Python is not allowed here: %s\n%s\n\n' "$1" "$2" >&2
    failed=1
}

# git grep exits 1 for "no match"; anything higher is a real error.
search() {
    git grep --cached -nI "$@"
    [ $? -le 1 ] || { echo "no-python: git grep failed" >&2; exit 2; }
}

files=$(git ls-files --cached) || exit 2

report "files" "$(printf '%s\n' "$files" | grep -iE \
    '\.(py|pyw|pyi|pyc|pyo|pyd|pyx|pxd|ipynb|whl)$|(^|/)(requirements[^/]*\.txt|pyproject\.toml|setup\.cfg|pipfile(\.lock)?|poetry\.lock|uv\.lock|tox\.ini|environment\.ya?ml|\.python-version)$|(^|/)(__pycache__|\.?venv)/')"

out=$(search -E '^#!.*(python|pypy|[ /]uv )') || exit 2
report "script interpreters" "$out"

out=$(search -iE '^[[:space:]]*(name = )?"?(pyo3|numpy|cpython|python3?-sys|rustpython|inline-python|maturin)[a-z0-9_-]*"?([[:space:]]*(=|$)|\.)|^\[.*dependencies\.(pyo3|numpy|cpython|rustpython|inline-python)' \
    -- '*Cargo.toml' '*Cargo.lock') || exit 2
report "crates that embed or bind Python" "$out"

out=$(search -E '(^|[^[:alnum:]_-])(python[0-9.]*|pip[0-9.]*|pipx|uvx|uv|poetry|conda)(\.exe)?([^[:alnum:]_-]|$)|(^|[^[:alnum:]_./-])py(\.exe)?[[:space:]]+-|setup-(python|uv)' \
    -- '.github/' '.githooks/' '*.sh' '*.ps1' '*.cmd' '*.bat' '*.toml' '*package.json' \
       '*Makefile' '*justfile' '*Dockerfile*' ':!scripts/no-python.sh') || exit 2
report "commands" "$out"

out=$(search -E 'Command::new\([[:space:]]*"([^"]*[/\\])?(python[0-9.]*|py|pip[0-9.]*|uv|uvx)(\.exe)?"' -- '*.rs') || exit 2
report "processes started from Rust" "$out"

[ "$failed" -eq 0 ] && echo "no-python: clean"
exit "$failed"
