"""The command line, the installer and the MCP clients that it configures: main.rs, cli.rs, mcp_setup.rs,
jsonc_edit.rs and hook.rs."""
import os
import shutil

from side_by_side import case
from test.harness import held

COMMANDS = ["job", "log", "stats", "bench", "install", "uninstall", "shim", "hook", "daemon", "config"]


@case("cli", own=True, rows=True)
def help_texts(s):
    for args in (["-h"], ["--help"], ["help"], ["help", "-h"], ["--version"], ["-V"], *(["help", name] for name in COMMANDS), *([name, "--help"] for name in COMMANDS), *([name, "-h"] for name in COMMANDS),
                 ["job", "output", "--help"], ["shim", "install", "-h"], ["hook", "claude", "--help"], ["daemon", "stop", "-h"], ["config", "set", "--help"]):
        s.cli(args)
    s.cli(["daemon", "status"])
    s.record("nothing was written", os.path.exists(s.data()))


@case("cli", own=True, rows=True)
def refused_arguments(s):
    """Only lines that the parser refuses: nothing here installs, removes or starts anything."""
    for line in """
        |help nope|help log extra|--help log|--unknown -c x|-c|-Command|--raw|--no-daemon|--mcp extra|nope|-x
        bench notanumber|bench 0|bench --unknown|bench 5 10|bench -1|stats --unknown|stats extra
        log|log abc --lines bad|log abc --lines 0..10|log abc --lines 0..|log abc --lines ..|log abc --lines ..10|log abc --lines 1..2..3|log abc --lines 50..10|log abc --lines|log abc --pattern
        log abc --pattern a --pattern b|log abc --unknown|log abc extra|log abc --lines 1..5 --lines 6..10|log abc -i -i
        job output j1 --since-line 7 --tail=3|job output j1 --since-line=7 3|job output j1 since_line=7 --tail 3|job output j1 --wait-ms nope|job output j1 --pattern|job output j1 --wait-for a --wait-for b
        job output j1 --pattern a --pattern=b|job list extra|job output|job output j1 bad|job output j1 0|job output j1 5 extra|job output j1 --since-line|job output j1 --since-line x|job output j1 --bogus
        job input|job input --eof|job input j1 a b|job input j1 --wait-for|job input j1 --wait-for a --wait-for b|job input j1 --wait-ms|job input j1 --wait-ms nope|job input j1 --wait-ms 1 --wait-ms 2
        job input j1 --bogus|job kill|job kill j1 extra|job --unknown|job nope
        daemon|daemon restart|daemon stop extra|daemon stop --force --force|daemon stop --force extra|daemon status --force|config|config get a b|config set max_lines|config set max_lines 1 extra
        config reset extra|config unknown|shim|shim uninstall|shim install --unknown|shim install a b|hook|hook other|hook claude extra
        install --unknown|install --hooks|install dir1 dir2|install --mcp=|install --mcp=bogus|install --mcp --mcp=claude|install --dir|install --mcp=claude,bogus
        uninstall --unknown|uninstall --mcp=nope|uninstall --mcp --mcp=claude|uninstall dir1 dir2|uninstall --dir
    """.strip().splitlines():
        for args in line.strip().split("|"):
            s.cli(args.split())
    s.cli([])
    s.cli(["-c", ""])
    s.cli(["-c", "echo a", "extra"])
    s.cli(["-c", "echo", "a", "--raw"])


@case("cli", own=True, rows=True)
def forms_of_a_command(s):
    s.write("s.txt", "x\n")
    for args in (["-c", "echo --help"], ["/c", "echo a"], ["/C", "echo a"], ["--raw", "-c", "echo a"], ["-c", "--raw", "echo a"], ["--no-daemon", "--raw", "-c", "echo a"], ["-Command", "echo --help"],
                 ["-command", "echo a"], ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", "$v = 2 + 3; $v"], ["-ExecutionPolicy", "Bypass", "-Command", "echo a"], ["-lc", "echo a"],
                 ["-NoProfile", "-c", "echo a"], ["-Command", "Get-ChildItem"], ["-Command", "Get-Content s.txt"], ["-Command", "ls; pwd"], ["-Command", "cat s.txt | % { $_ + 1 }"],
                 ["-Command", "echo", "a"], ["hook", "claude"], ["hook", "uninstall"], ["job"], ["job", "list"], ["job", "output", "j1"], ["job", "kill", "all"], ["job", "kill", "j9"],
                 ["job", "input", "j1", "x"], ["job", "input", "j1", "--", "--flag-like"], ["daemon", "start"], ["daemon", "start"], ["daemon", "stop"], ["daemon", "stop"], ["daemon", "stop", "-f"]):
        s.cli(args)
        s.cli(args, label=f"{args} with a hook event", input=b'{"tool_input":{"command":"ls"}}') if args[0] == "hook" else None


CLIENTS = ["claude", "codex", "gemini", "antigravity", "cursor", "vscode", "windsurf", "claude-desktop", "opencode"]
HOME = {
    ".claude.json": '{\n  "zeta": true,\n  "mcpServers": {\n    "other": {\n      "command": "other.exe",\n      "args": []\n    }\n  },\n  "alpha": 42\n}\n',
    ".codex/config.toml": '# Top-level user comment\nmodel = "gpt-5"\n\n# Keep this sibling server comment\n[mcp_servers.filesystem]\ncommand = "npx"\nargs = ["-y", "@modelcontextprotocol/server-filesystem"]\n',
    ".gemini/settings.json": "{}\n", ".gemini/config/mcp_config.json": "", ".cursor/mcp.json": '{"mcpServers":{"x":{"command":"x"}}}',
    "AppData/Roaming/Code/User/mcp.json": '// VS Code MCP configuration\n{\n  /* Keep this block comment */\n  "inputs": [],\n  "servers": {\n    // Existing sibling server\n    "sibling": {\n'
                                          '      "type": "stdio",\n      "command": "sibling.exe",\n      "args": ["--serve",],\n    },\n  },\n}\n',
    ".config/opencode/opencode.json": '{\n    // OpenCode user settings\n    "$schema": "https://opencode.ai/config.json",\n    /* MCP servers table */\n    "mcp": {\n        "docs": {\n            "type": "local",\n'
                                      '            "command": ["docs-mcp",],\n            "enabled": true,\n        },\n    },\n    "theme": "dark",\n}\n',
    ".claude/settings.json": '{"zeta":1,"hooks":{"PreToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"other.cmd"}]},{"matcher":"Bash","hooks":[{"type":"command",'
                             '"command":"\\"C:/axish/bin/axish.exe\\" hook claude","timeout":5}]}]},"alpha":2}'}


def seed(s, files):
    for name, content in files.items():
        s.write(os.path.join(s.box.home, name), content)


def state(s, label):
    """The settings of the clients as they are, and the names of what is installed."""
    s.tree(label, s.box.home)
    s.record(label + ": installed", sorted(os.path.relpath(path, s.box.data) for path in s.box.files() if "\\logs\\" not in path and "stats" not in path))


def install_steps(s, *steps):
    for args in steps:
        s.cli(args)
        state(s, "after " + " ".join(args))


@case("setup", own=True)
def nothing_to_configure(s):
    install_steps(s, ["install", "--mcp", "--dry-run"], ["install", "--mcp"], ["install", "--mcp"], ["uninstall"], ["uninstall", "--all"], ["uninstall", "--all"])


@case("setup", own=True)
def all_clients_from_nothing(s):
    install_steps(s, ["install", "--mcp=all", "--shims", "--dry-run"], ["install", "--mcp=all", "--shims"], ["install", "--mcp=all"], ["install", "--all"], ["uninstall", "--all", "--dry-run"],
                  ["uninstall", "--mcp=cursor,vscode"], ["uninstall", "--shims"], ["uninstall", "--all"])


@case("setup", own=True)
def all_clients_with_settings_of_the_user(s):
    seed(s, HOME)
    install_steps(s, ["install", "--mcp", "--dry-run"], ["install", "--mcp"], ["install", "--mcp", "all"], ["uninstall", "--mcp"], ["install", "--mcp=all"], ["uninstall", "--dry-run"], ["uninstall"],
                  ["install", "--dir", os.path.join(s.box.root, "tools"), "--mcp"], ["install", "--mcp"], ["uninstall", "--binary", os.path.join(s.box.root, "tools")], ["uninstall", "--all"])


@case("setup", own=True)
def each_client_alone(s):
    for client in CLIENTS:
        install_steps(s, ["install", f"--mcp={client}"], ["uninstall", f"--mcp={client}"])


@case("setup", own=True)
def detection_of_the_clients(s):
    for folder in (".gemini/config", ".gemini", ".cursor", "AppData/Roaming/Code/User", ".codeium/windsurf", ".config/opencode", "AppData/Roaming/Claude", ".claude", ".codex", "AppData/Roaming/devin"):
        s.write(os.path.join(s.box.home, folder), None)
        s.cli(["install", "--mcp", "--dry-run"], label="with " + folder)
    install_steps(s, ["install", "--mcp"], ["uninstall", "--mcp"])


@case("setup", own=True)
def windsurf_and_its_new_name(s):
    entry = '{"mcpServers":{"axish":{"command":"old.exe","args":["--mcp"]},"keep":{"command":"k"}}}'
    for folders in ([".codeium/windsurf"], [".codeium/windsurf", "AppData/Roaming/devin"], ["AppData/Roaming/devin"]):
        shutil.rmtree(s.box.home)
        os.makedirs(s.box.home)
        for folder in folders:
            seed(s, {f"{folder}/mcp_config.json": entry, f"{folder}/mcp.json": entry})
        state(s, f"start {folders}")
        install_steps(s, ["install", "--mcp=windsurf"], ["uninstall", "--mcp=windsurf"])


@case("setup", own=True)
def damaged_settings_stay_as_they_are(s):
    good = {".claude.json": HOME[".claude.json"], ".codex/config.toml": HOME[".codex/config.toml"]}
    for number, bad in enumerate(["{ invalid json", "   // only comment", "{ not valid json", '{"a": 1} trailing', "{ /* unterminated", '{"a": [1,,2]}', '{"a": "unterminated}', "[]", "5",
                                  '{"mcpServers": 5, "servers": 5}', '{"mcpServers": null, "servers": null}', '{"mcpServers": {"axish": 1}, "servers": {"axish": 1}}', "\ufeff{}", "{}", "{ }\r\n",
                                  '{\r\n\t"a": 1\r\n}\r\n', '{"mcpServers":{},"servers":{}}', '\ufeff// c\n{\n  "servers": {\n    "o": {\n      "command": "o",\n    },\n  },\n}\n', '{"a": "\\u00e9\\n", "b": 1.50, "c": 1e3}']):
        seed(s, {**good, ".cursor/mcp.json": bad, "AppData/Roaming/Code/User/mcp.json": bad})
        s.cli(["install", "--mcp=claude,cursor,codex,vscode", "--dry-run"], label=f"dry run {number}")
        s.cli(["install", "--mcp=claude,cursor,codex,vscode"], label=f"install {number}")
        state(s, f"installed {number}")
        s.cli(["uninstall", "--mcp=claude,cursor,codex,vscode"], label=f"uninstall {number}")
        state(s, f"uninstalled {number}")
    for number, bad in enumerate(["[broken", "a = ", "mcp_servers = 5", "[mcp_servers]\naxish = 1", "[mcp_servers.axish]\ncommand = 'old'\nargs = []\nenv = { A = '1' }\n[other]\nx=1", "", "# only\n",
                                  '[mcp_servers]\nother = { command = "o" }\n', "a = 1\r\n[mcp_servers.x]\r\ncommand = 'x' # tail\r\n", "mcp_servers.y.command = 'y'\n"]):
        seed(s, {".codex/config.toml": bad})
        install_steps(s, ["install", "--mcp=codex"], ["uninstall", "--mcp=codex"])


@case("setup", own=True, env={"APPDATA": None})
def no_appdata(s):
    seed(s, {".cursor/mcp.json": "{}", ".config/opencode/opencode.json": "{}"})
    install_steps(s, ["install", "--mcp"], ["install", "--mcp=all", "--dry-run"], ["install", "--mcp=all"], ["uninstall", "--mcp=all"])


@case("setup", own=True)
def the_retired_hook(s):
    for number, settings in enumerate([HOME[".claude/settings.json"], '{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"\\"C:/axish/bin/axish.exe\\" hook claude"}]}]}}',
                                       '{\n  "hooks": {},\n  "a": 1\n}\n', "{ broken", '{"hooks": 5}', '// c\n{"hooks":{"PreToolUse":[]}}']):
        seed(s, {".claude/settings.json": settings})
        s.cli(["hook", "uninstall"], label=f"uninstall {number}")
        state(s, f"after {number}")
        seed(s, {".claude/settings.json": settings})
        s.cli(["install"], label=f"install {number}")
        state(s, f"installed {number}")


@case("setup", own=True)
def files_in_use(s):
    s.cli(["install", "--shims"])
    installed, shim = s.data("bin", "axish.exe"), s.data("shims", "python.exe")
    with held(installed, share=5, access=0x80000000):  # as while it runs: no writes, but a rename
        install_steps(s, ["install"])
    install_steps(s, ["install"])
    with held(shim, share=1, access=0x80000000):
        install_steps(s, ["uninstall", "--shims"], ["install", "--shims"], ["shim", "install"])
    install_steps(s, ["uninstall", "--shims"])
    with held(installed, share=1, access=0x80000000):
        install_steps(s, ["uninstall", "--binary"])
    install_steps(s, ["uninstall", "--binary"], ["shim", "install", os.path.join(s.box.root, "myshims")])
    s.record("shims", sorted(os.listdir(os.path.join(s.box.root, "myshims"))))
