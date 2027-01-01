# For aims.sh and rules.sh: builds Teumi at a commit of this repository, once, and prints where the program is. Needs $repo.
kept=${XDG_CACHE_HOME:-$HOME/.cache}/teumi-aims   # not in the bench folder: agents can't read that, their own program included
mkdir -p "$kept"

build() {
  local commit out tree
  commit=$(git -C "$repo" rev-parse --short=12 "$1^{commit}")
  out=$kept/teumi-$commit
  if [ ! -x "$out" ]; then
    echo "Building Teumi at $commit" >&2
    # A build folder for each: two versions in one could pass each other's parts off as fresh.
    tree=$(mktemp -d)/teumi
    git -C "$repo" worktree add --quiet --detach "$tree" "$commit" >&2
    (cd "$tree" && CARGO_TARGET_DIR="$tree-target" cargo build --release --locked -p teumi-cli >&2)
    cp "$tree-target/release/teumi" "$out"
    git -C "$repo" worktree remove --force "$tree" >&2
    rm -rf "${tree:?}-target"
  fi
  echo "$out"
}
