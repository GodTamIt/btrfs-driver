# Git worktrees

The repository is set up as a bare clone with one worktree per branch, so you
can keep several branches checked out side by side without stashing.

## Layout

```
btrfs-driver/
├── .bare/        # the bare clone: objects, refs, config
├── .git          # a file containing "gitdir: <abs path>/btrfs-driver/.bare"
├── main/         # a worktree for main
└── my-change/    # a worktree for the branch my-change
```

Each branch lives in a sibling directory with the same name. Run Cargo and
`just` from inside a worktree such as `main/`, never from the bare parent.

## Set up

You need a Git build with SHA-256 support. From the directory that will hold
everything:

```sh
mkdir btrfs-driver && cd btrfs-driver
git clone --bare git@github.com:GodTamIt/btrfs-driver.git .bare
printf 'gitdir: %s/.bare\n' "$PWD" > .git
git config remote.origin.fetch '+refs/heads/*:refs/remotes/origin/*'
git fetch origin
git worktree add main main
git branch --set-upstream-to=origin/main main
```

## Start a branch

From `btrfs-driver/`:

```sh
git worktree add -b my-change my-change main
```

That creates the branch `my-change` from `main` and checks it out in
`btrfs-driver/my-change/`. When you're done with it, remove it with
`git worktree remove my-change`.
