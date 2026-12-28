-- Bundled WezTerm configuration for Volna on Windows.
--
-- Deliberately minimal: Volna draws its own interface and only needs a
-- terminal that passes the Kitty graphics protocol through, so real cover
-- art works exactly like on the Linux reference build. Specifying any
-- config file also makes WezTerm open a fresh window instead of attaching
-- to an already running instance (its publish/resolve step reports
-- NoConnectNoPublish), so double-clicking the launcher always yields a
-- window of its own.
--
-- WezTerm reads Lua configuration only; a TOML file here fails to parse
-- ("unexpected symbol near #") and the terminal exits before opening a
-- window.

return {
    -- Cover art is drawn with the Kitty graphics protocol.
    enable_kitty_graphics = true,

    -- A comfortable first window; Volna adapts to any resize afterwards.
    initial_cols = 120,
    initial_rows = 36,
}
