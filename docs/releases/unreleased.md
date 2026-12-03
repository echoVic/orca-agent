# Unreleased

The console Threads column now has an inline conversation-search mode. Use `Ctrl+S`, `/` while Threads is focused, or click its search row. Results show match highlights and a count, and opening a result clears the query. An open composer menu keeps focus, and command pages that bind `Ctrl+S` use it for their own action. When the console is hidden, `Ctrl+S` opens Sessions search.

控制台的 Threads 栏现在支持行内会话搜索。按 `Ctrl+S`、焦点在 Threads 时按 `/`，或点击搜索行即可开始搜索。结果会高亮匹配文字并显示数量，打开会话后会清空搜索词。输入区菜单打开时会保留焦点，命令页面如果绑定了 `Ctrl+S`，就会执行页面自己的操作。控制台隐藏时，`Ctrl+S` 会打开 Sessions 搜索。

The subagent and terminal fixes are in the [v0.5.32 release notes](v0.5.32.md).

- Terminal Review groups staged and unstaged changes. Stage or unstage files and individual hunks, commit staged changes, and confirm a push from the console. Review never force-pushes and returns promptly if Git would prompt for credentials. Press `Esc` to request cancellation of a running commit or push.
- Open a changed file in `$VISUAL` or `$EDITOR`, or add a hunk and its line range to the main conversation draft with `Enter`.
