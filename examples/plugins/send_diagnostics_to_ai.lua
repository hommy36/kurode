-- Example Kurode plugin: send the active file's LSP diagnostics to the
-- active AI CLI terminal (bracketed paste, no automatic submit).
--
-- Copy to `<config_dir>/plugins/` or `<workspace>/.kurode/plugins/` and run
-- `Plugins: Reload All` in the command palette (workspace plugins also need
-- `Plugins: Trust Workspace Plugins`).

ide.register_command({
    id = "ai.fix_current_diagnostics",
    title = "AI: Send current file diagnostics to active CLI",
    keybinding = "Alt+Shift+D",
}, function()
    local path = ide.buffer.path()
    local diags = ide.buffer.diagnostics()
    if not path or #diags == 0 then
        ide.ui.notify("当前文件没有 LSP 诊断错误", "info")
        return
    end

    local lines = { string.format("请修复 @%s 中的以下编译/静态检查问题：", path) }
    for _, d in ipairs(diags) do
        table.insert(lines, string.format("- L%d [%s]: %s", d.line, d.severity, d.message))
    end

    local pty = ide.pty.active()
    if pty then
        ide.pty.send(pty.id, table.concat(lines, "\n"), false)
        ide.ui.notify("已将 " .. #diags .. " 条诊断发送至 " .. pty.name, "info")
    else
        ide.ui.notify("未找到活跃的 AI CLI 终端", "warn")
    end
end)
