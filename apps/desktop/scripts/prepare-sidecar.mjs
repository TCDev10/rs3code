import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";

const __dirname = NodePath.dirname(NodeURL.fileURLToPath(import.meta.url));
const desktopDir = NodePath.resolve(__dirname, "..");
const repoRoot = NodePath.resolve(desktopDir, "..", "..");
const serverDir = NodePath.join(repoRoot, "apps", "server");
const serverDistDir = NodePath.join(serverDir, "dist");
const serverPkgPath = NodePath.join(serverDir, "package.json");
const stageDir = NodePath.join(desktopDir, "src-tauri", "resources", "server");

const RUNTIME_EXTERNAL_PREFIXES = [
  "@cursor/sdk",
  "playwright-core",
  "node-pty",
  "ffi-rs",
  "@yuuang/",
  "@ff-labs/",
  "transcribe-cpp",
  "@transcribe-cpp/",
  "koffi",
  "@koromix/",
  "@breezystack/lamejs",
  "speech-rule-engine",
  "@xmldom/xmldom",
  "commander",
  "wicked-good-xpath",
  "@napi-rs/keyring",
  "node-gyp-build",
  "node-addon-api",
  "bufferutil",
  "utf-8-validate",
];

const RUNTIME_EXTERNAL_EXACT = new Set([
  "@bufbuild/protobuf",
  "@connectrpc/connect",
  "@connectrpc/connect-node",
  "@connectrpc/connect-web",
  "@statsig/js-client",
  "@statsig/client-core",
  "zod",
  "undici",
  "@fastify/busboy",
]);

function isRuntimeExternal(name) {
  return (
    RUNTIME_EXTERNAL_PREFIXES.some((prefix) => name.startsWith(prefix)) ||
    RUNTIME_EXTERNAL_EXACT.has(name)
  );
}

function resolveInstalledVersion(pkgName, fallbackVersion) {
  const pkgJsonPath = NodePath.join(serverDir, "node_modules", pkgName, "package.json");
  if (NodeFS.existsSync(pkgJsonPath)) {
    const pkg = JSON.parse(NodeFS.readFileSync(pkgJsonPath, "utf8"));
    if (typeof pkg.version === "string" && pkg.version.length > 0) {
      return pkg.version;
    }
  }
  return fallbackVersion;
}

if (!NodeFS.existsSync(NodePath.join(serverDistDir, "bin.mjs"))) {
  console.error(
    `Missing built server entry at ${NodePath.join(serverDistDir, "bin.mjs")}. Run "vp run --filter t3 build" first.`,
  );
  process.exit(1);
}

NodeFS.rmSync(stageDir, { recursive: true, force: true });
NodeFS.mkdirSync(stageDir, { recursive: true });
NodeFS.cpSync(serverDistDir, NodePath.join(stageDir, "dist"), { recursive: true });

const serverPkg = JSON.parse(NodeFS.readFileSync(serverPkgPath, "utf8"));
const runtimeDeps = {};
for (const [name, version] of Object.entries(serverPkg.dependencies ?? {})) {
  if (!isRuntimeExternal(name)) continue;
  runtimeDeps[name] = resolveInstalledVersion(name, version);
}

NodeFS.writeFileSync(
  NodePath.join(stageDir, "package.json"),
  `${JSON.stringify(
    {
      name: "rs3code-server-sidecar",
      version: serverPkg.version ?? "0.1.0",
      private: true,
      type: "module",
      dependencies: runtimeDeps,
    },
    null,
    2,
  )}\n`,
);

NodeFS.writeFileSync(NodePath.join(stageDir, "pnpm-workspace.yaml"), "nodeLinker: hoisted\n");

// oxlint-disable-next-line t3code/no-global-process-runtime -- standalone Node build script
const isWindows = process.platform === "win32";

function runPackageManager(command, args, options = {}) {
  if (isWindows) {
    return NodeChildProcess.spawnSync(
      "cmd.exe",
      ["/d", "/s", "/c", [command, ...args].join(" ")],
      options,
    );
  }
  return NodeChildProcess.spawnSync(command, args, options);
}

function hasCommand(command) {
  const probe = runPackageManager(command, ["--version"], { stdio: "ignore" });
  return probe.status === 0;
}

const pnpmInstallArgs = ["install", "--prod", "--no-lockfile", "--ignore-scripts"];
let installResult;
if (hasCommand("pnpm")) {
  installResult = runPackageManager("pnpm", pnpmInstallArgs, { cwd: stageDir, stdio: "inherit" });
} else if (hasCommand("corepack")) {
  installResult = runPackageManager("corepack", ["pnpm", ...pnpmInstallArgs], {
    cwd: stageDir,
    stdio: "inherit",
  });
} else if (hasCommand("npm")) {
  installResult = runPackageManager(
    "npm",
    ["install", "--omit=dev", "--no-package-lock", "--ignore-scripts"],
    { cwd: stageDir, stdio: "inherit" },
  );
} else {
  console.error(
    "Failed to install sidecar runtime dependencies: pnpm, corepack, and npm are unavailable.",
  );
  process.exit(1);
}

if (installResult.status !== 0) {
  console.error("Failed to install sidecar runtime dependencies.");
  process.exit(installResult.status ?? 1);
}

// oxlint-disable-next-line t3code/no-global-process-runtime -- standalone Node build script
const platformKey = `${process.platform}-${process.arch}`;
const prebuildsDir = NodePath.join(stageDir, "node_modules", "node-pty", "prebuilds");
if (NodeFS.existsSync(prebuildsDir) && process.env.RS3CODE_KEEP_ALL_PREBUILDS !== "1") {
  for (const entry of NodeFS.readdirSync(prebuildsDir)) {
    if (entry !== platformKey) {
      NodeFS.rmSync(NodePath.join(prebuildsDir, entry), { recursive: true, force: true });
    }
  }
}

for (const cleanupTarget of [
  "pnpm-workspace.yaml",
  "pnpm-lock.yaml",
  NodePath.join("node_modules", ".pnpm"),
  NodePath.join("node_modules", ".bin"),
  NodePath.join("node_modules", ".modules.yaml"),
  NodePath.join("node_modules", ".pnpm-workspace-state-v1.json"),
]) {
  NodeFS.rmSync(NodePath.join(stageDir, cleanupTarget), { recursive: true, force: true });
}

const rustBinaryName = isWindows ? "rs3-server.exe" : "rs3-server";
const rustCandidates = [
  NodePath.join(repoRoot, "crates", "rs3-server", "target", "release", rustBinaryName),
  NodePath.join(repoRoot, "crates", "rs3-server", "target", "debug", rustBinaryName),
];
const rustBinarySrc = rustCandidates.find((candidate) => NodeFS.existsSync(candidate));
if (!rustBinarySrc) {
  console.error(
    `Missing built rs3-server binary. Checked: ${rustCandidates.join(", ")}. Build crates/rs3-server first.`,
  );
  process.exit(1);
}
NodeFS.copyFileSync(rustBinarySrc, NodePath.join(stageDir, rustBinaryName));
console.log(`Bundled Rust sidecar binary from ${rustBinarySrc}`);

console.log(`Prepared sidecar resources in ${stageDir}`);
