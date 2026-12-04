#!/bin/sh
# Build a small, local-only workspace for exploring agentdisk.
set -eu

if [ "$#" -gt 1 ] || [ "${1:-x}" = --help ]; then
    echo "Usage: $0 [empty-directory]"
    [ "$#" -eq 1 ] && [ "$1" = --help ] && exit 0
    exit 2
fi
command -v git >/dev/null || { echo 'Git is required.' >&2; exit 1; }

if [ "$#" -eq 0 ]; then
    sample=$(mktemp -d "${TMPDIR:-/tmp}/agentdisk-sample.XXXXXX")
else
    [ -n "$1" ] || { echo 'Choose a directory for the sample.' >&2; exit 1; }
    case $1 in /*) sample=$1 ;; *) sample=$PWD/$1 ;; esac
    while [ "$sample" != / ] && [ "$sample" != "${sample%/}" ]; do sample=${sample%/}; done
    if [ -L "$sample" ] || { [ -e "$sample" ] && [ ! -d "$sample" ]; }; then
        echo "Expected a directory: $sample" >&2; exit 1
    fi
    if [ -d "$sample" ]; then
        for entry in "$sample"/* "$sample"/.[!.]* "$sample"/..?*; do
            if [ -e "$entry" ] || [ -L "$entry" ]; then
                echo "Directory is not empty: $sample" >&2; exit 1
            fi
        done
    else
        mkdir "$sample"
    fi
fi
CDPATH= cd -P "$sample"
sample=$PWD
projects=$sample/projects
mkdir "$projects"
repo=$projects/orchard
mkdir -p "$repo/web/node_modules" "$repo/tool/target" "$repo/recent/node_modules" "$repo/unmarked/target"
printf '%s\n' 'node_modules/' 'target/' '.env' > "$repo/.gitignore"
printf '%s\n' '{"name":"orchard-web"}' > "$repo/web/package.json"
printf '%s\n' '[package]' 'name = "orchard-tool"' 'version = "0.1.0"' > "$repo/tool/Cargo.toml"
printf '%s\n' '{"name":"orchard-recent"}' > "$repo/recent/package.json"
for build in web/node_modules tool/target recent/node_modules unmarked/target; do
    awk 'BEGIN { for (i = 1; i <= 512; i++) print "Example build record", i }' > "$repo/$build/sample.txt"
done

# Keep the sample independent of the caller's repository, Git hooks and identity.
sample_git() {
    env -i PATH="$PATH" GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
        git -C "$repo" -c user.name='Example Author' -c user.email=sample@example.invalid \
        -c core.hooksPath=/dev/null -c init.defaultBranch=main "$@"
}
sample_git init -q --template=
sample_git add .gitignore web/package.json tool/Cargo.toml recent/package.json
sample_git commit -qm 'Create sample project markers'
sample_git worktree add -q -b sample-clean "$projects/clean"
sample_git worktree add -q -b sample-kept "$projects/kept"
printf '%s\n' 'EXAMPLE_MODE=sample' > "$projects/kept/.env"

# BSD and GNU touch both accept this timestamp. Include directories and each
# linked worktree's .git file so a single recent entry cannot mask the old data.
for old in "$repo/web/node_modules" "$repo/tool/target" "$projects/clean" "$projects/kept"; do
    find "$old" -depth -exec touch -t 200001010000 {} +
done

printf 'Sample projects created in %s\n\nTry these commands in a terminal:\n(\n    cd ' "$sample"
# Quote the path for a shell, including any embedded single quotes.
printf "'"
printf '%s' "$sample" | sed "s/'/'\\\\''/g"
printf "' || exit 1\n"
cat <<'COMMANDS'
    set -eu
    sample_agentdisk() {
        env -i PATH="$PATH" HOME="$PWD" AGENTDISK_HOME="$PWD/.agentdisk" \
            GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_CEILING_DIRECTORIES="$PWD" \
            agentdisk "$@"
    }
    sample_agentdisk scan --no-agents -p projects
    sample_agentdisk plan --no-agents -p projects
    sample_agentdisk explain projects/kept
    printf 'Enter the plan ID shown above: '
    IFS= read -r plan_id
    sample_agentdisk apply "$plan_id"
    sample_agentdisk restore "$plan_id"
)
COMMANDS
