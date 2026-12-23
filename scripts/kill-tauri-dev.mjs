#!/usr/bin/env node
// 开发启动前的清理：只结束本项目 target/debug 下的旧开发实例。
// 已安装的 Levitaire、release 构建以及其他目录的进程一律不动。
import { execFileSync } from "node:child_process";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");

function normalizePath(value) {
  const normalized = value.replace(/\\/g, "/");
  return process.platform === "win32" ? normalized.toLowerCase() : normalized;
}

if (process.platform === "win32") {
  const devBinaryDir = `${normalizePath(resolve(repoRoot, "src-tauri", "target", "debug"))}/`;
  let processes = [];
  try {
    const output = execFileSync(
      "powershell",
      [
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); Get-CimInstance Win32_Process -Filter \"Name='levitaire.exe'\" | Select-Object ProcessId, ExecutablePath | ConvertTo-Json -Compress",
      ],
      { encoding: "utf-8", stdio: ["pipe", "pipe", "pipe"] },
    ).trim();
    if (output) {
      const parsed = JSON.parse(output);
      processes = Array.isArray(parsed) ? parsed : [parsed];
    }
  } catch (error) {
    // 查询/解析失败不能与「没有匹配进程」混为一谈：明确警告，避免旧实例复用了新启动
    console.warn(
      `无法检查旧开发实例（将继续启动，若窗口仍是旧版本请手动结束 levitaire.exe）：${error?.message ?? error}`,
    );
  }

  let stopped = 0;
  for (const proc of processes) {
    if (!proc || typeof proc.ExecutablePath !== "string") continue;
    if (!normalizePath(proc.ExecutablePath).startsWith(devBinaryDir)) {
      console.log(`跳过非本项目的 Levitaire 进程（PID ${proc.ProcessId}）：${proc.ExecutablePath}`);
      continue;
    }
    try {
      execFileSync("taskkill", ["/PID", String(proc.ProcessId), "/F"], { stdio: "ignore" });
      stopped += 1;
    } catch {
      // 进程可能已退出
    }
  }
  if (stopped > 0) {
    console.log(`Stopped ${stopped} existing Levitaire dev instance(s)`);
  }
}
