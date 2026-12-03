# Unreleased

The subagent and terminal fixes are in the [v0.5.32 release notes](v0.5.32.md).

- Terminal Review groups staged and unstaged changes. Stage or unstage files and individual hunks, commit staged changes, and confirm a push from the console. Review never force-pushes and returns promptly if Git would prompt for credentials. Press `Esc` to request cancellation of a running commit or push.
- Open a changed file in `$VISUAL` or `$EDITOR`, or add a hunk and its line range to the main conversation draft with `Enter`.
