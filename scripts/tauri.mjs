#!/usr/bin/env node
// Tauri CLI 包装器：仅在 `tauri dev` 前清理本项目的旧开发实例与 1420 端口。
// 版本查询、build、signer 等其他命令不触碰任何进程。
import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const args = process.argv.slice(2);

// 需要带参数的全局选项（如 `--config dev build` 里的 dev 不是命令）
const OPTIONS_WITH_VALUE = new Set(["-c", "--config", "--log"]);

function findCommand(argv) {
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (OPTIONS_WITH_VALUE.has(arg)) {
      i += 1;
      continue;
    }
    if (!arg.startsWith("-")) return arg;
  }
  return null;
}

if (findCommand(args) === "dev") {
  for (const script of ["kill-tauri-dev.mjs", "kill-port.mjs"]) {
    const cleanup = spawnSync(process.execPath, [join(repoRoot, "scripts", script)], {
      cwd: repoRoot,
      stdio: "inherit",
    });
    if (cleanup.error) {
      console.error(`执行 ${script} 失败：${cleanup.error.message}`);
      process.exit(1);
    }
    if (cleanup.status !== 0) {
      process.exit(cleanup.status ?? 1);
    }
  }
}

const cli = join(repoRoot, "node_modules", "@tauri-apps", "cli", "tauri.js");
if (!existsSync(cli)) {
  console.error("找不到 tauri CLI 入口，请确认已执行 npm install。");
  process.exit(1);
}

const result = spawnSync(process.execPath, [cli, ...args], {
  cwd: repoRoot,
  stdio: "inherit",
});
if (result.error) {
  console.error(`启动 tauri CLI 失败：${result.error.message}`);
  process.exit(1);
}
process.exit(result.status ?? 1);
