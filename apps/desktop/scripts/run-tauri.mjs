import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeModule from "node:module";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";

const __dirname = NodePath.dirname(NodeURL.fileURLToPath(import.meta.url));
const desktopDir = NodePath.resolve(__dirname, "..");
const tauriDir = NodePath.join(desktopDir, "src-tauri");
const args = process.argv.slice(2);

if (args.length === 0) {
  console.error("Usage: node scripts/run-tauri.mjs <subcommand> [args...]");
  process.exit(1);
}

function resolveLocalTauriCli() {
  try {
    const require = NodeModule.createRequire(import.meta.url);
    const pkgPath = require.resolve("@tauri-apps/cli/package.json");
    const cliEntry = NodePath.join(NodePath.dirname(pkgPath), "tauri.js");
    if (NodeFS.existsSync(cliEntry)) {
      return cliEntry;
    }
  } catch {
    // Fall back to cargo tauri when @tauri-apps/cli is unavailable.
  }
  return null;
}

const localTauriCli = resolveLocalTauriCli();
const result = localTauriCli
  ? NodeChildProcess.spawnSync(process.execPath, [localTauriCli, ...args], {
      cwd: tauriDir,
      stdio: "inherit",
    })
  : NodeChildProcess.spawnSync("cargo", ["tauri", ...args], {
      cwd: tauriDir,
      stdio: "inherit",
    });

if (result.error) {
  console.error(`Failed to launch Tauri CLI: ${result.error.message}`);
  process.exit(1);
}

process.exit(result.status ?? 1);
