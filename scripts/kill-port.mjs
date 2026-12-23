#!/usr/bin/env node
// 开发启动前的端口检查：只结束本项目启动的旧 Vite 进程。
// 端口被无关服务占用时保持其运行并明确报错，避免误杀其他程序。
import { execFileSync } from "node:child_process";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const port = 1420;
const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");

function normalize(text) {
  const normalized = text.replace(/\\/g, "/");
  return process.platform === "win32" ? normalized.toLowerCase() : normalized;
}

const normalizedRepoRoot = normalize(repoRoot);

/** 命令行里是否独立出现仓库路径（避免误匹配 levitaire-old 之类的兄弟目录）。 */
function commandLineInProject(commandLine) {
  const normalized = normalize(commandLine);
  let index = normalized.indexOf(normalizedRepoRoot);
  while (index !== -1) {
    const next = normalized[index + normalizedRepoRoot.length];
    if (next === undefined || next === "/" || next === " " || next === '"' || next === "'") {
      return true;
    }
    index = normalized.indexOf(normalizedRepoRoot, index + 1);
  }
  return false;
}

/** 判断进程是否属于本项目（可执行文件在仓库内，或命令行包含仓库路径）。 */
function belongsToProject(executablePath, commandLine) {
  if (typeof executablePath === "string" && normalize(executablePath).startsWith(`${normalizedRepoRoot}/`)) {
    return true;
  }
  if (typeof commandLine === "string" && commandLineInProject(commandLine)) {
    return true;
  }
  return false;
}

function listProcessesOnPortWindows() {
  const script = `
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$connections = Get-NetTCPConnection -LocalPort ${port} -ErrorAction SilentlyContinue |
  Where-Object { $_.RemotePort -eq 0 } |
  Select-Object -ExpandProperty OwningProcess -Unique
$result = foreach ($processId in $connections) {
  if ($processId -eq 0) { continue }
  $proc = Get-CimInstance Win32_Process -Filter "ProcessId=$processId" -ErrorAction SilentlyContinue
  # 进程在两次查询之间已退出：不再占用端口，直接跳过
  if ($proc) {
    [PSCustomObject]@{
      ProcessId = $proc.ProcessId
      Name = $proc.Name
      ExecutablePath = $proc.ExecutablePath
      CommandLine = $proc.CommandLine
    }
  }
}
$result | ConvertTo-Json -Compress
`;
  const output = execFileSync(
    "powershell",
    ["-NoProfile", "-NonInteractive", "-Command", script],
    { encoding: "utf-8", stdio: ["pipe", "pipe", "pipe"] },
  ).trim();
  if (!output) return [];
  const parsed = JSON.parse(output);
  return Array.isArray(parsed) ? parsed : [parsed];
}

function listProcessesOnPortPosix() {
  let pids = "";
  try {
    pids = execFileSync("lsof", ["-tiTCP:" + port, "-sTCP:LISTEN"], {
      encoding: "utf-8",
      stdio: ["pipe", "pipe", "pipe"],
    }).trim();
  } catch (error) {
    if (error?.code === "ENOENT") {
      throw new Error("未找到 lsof，无法检查端口占用", { cause: error });
    }
    // lsof 未找到监听进程时会以状态 1 退出，属于正常情况
    pids = String(error?.stdout ?? "").trim();
  }
  if (!pids) return [];
  // 同一进程的多个监听套接字会重复出现同一个 PID，先去重
  return [...new Set(pids.split(/\r?\n/).map((line) => line.trim()).filter(Boolean))]
    .map((pid) => {
      let commandLine = "";
      try {
        commandLine = execFileSync("ps", ["-o", "command=", "-p", pid], {
          encoding: "utf-8",
          stdio: ["pipe", "pipe", "pipe"],
        }).trim();
      } catch {
        // 进程可能已退出
      }
      return { ProcessId: Number(pid), Name: "unknown", ExecutablePath: null, CommandLine: commandLine };
    });
}

function killProcess(pid) {
  if (process.platform === "win32") {
    execFileSync("taskkill", ["/PID", String(pid), "/F"], { stdio: "ignore" });
  } else {
    execFileSync("kill", ["-9", String(pid)], { stdio: "ignore" });
  }
}

/** 进程是否仍存活：已退出的 PID 不能算作占用端口或取消失败。 */
function isProcessAlive(pid) {
  if (process.platform === "win32") {
    try {
      const output = execFileSync("tasklist", ["/FI", `PID eq ${pid}`, "/NH"], {
        encoding: "utf-8",
        stdio: ["ignore", "pipe", "ignore"],
      });
      return output.includes(String(pid));
    } catch {
      return false;
    }
  }
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return error?.code === "EPERM";
  }
}

try {
  const processes = process.platform === "win32"
    ? listProcessesOnPortWindows()
    : listProcessesOnPortPosix();
  const foreign = [];
  const killFailed = [];

  for (const proc of processes) {
    if (!proc || !proc.ProcessId) continue;
    if (!isProcessAlive(proc.ProcessId)) continue;
    if (!belongsToProject(proc.ExecutablePath, proc.CommandLine)) {
      foreign.push(proc);
      continue;
    }
    try {
      killProcess(proc.ProcessId);
      console.log(`Killed project process ${proc.ProcessId} on port ${port}`);
    } catch {
      // 进程在列表与 kill 之间自行退出不算失败
      if (isProcessAlive(proc.ProcessId)) killFailed.push(proc);
    }
  }

  if (foreign.length > 0 || killFailed.length > 0) {
    const format = (proc) => {
      const label = proc.Name ? `${proc.Name} ` : "";
      const path = proc.ExecutablePath ? `，${proc.ExecutablePath}` : "";
      return `  · PID ${proc.ProcessId}（${label}${path}）`;
    };
    const sections = [];
    if (foreign.length > 0) {
      sections.push(
        `端口 ${port} 已被其他程序占用，未自动结束：\n${foreign.map(format).join("\n")}`,
      );
    }
    if (killFailed.length > 0) {
      sections.push(
        `端口 ${port} 上本项目的旧进程未能结束：\n${killFailed.map(format).join("\n")}`,
      );
    }
    const hints = [];
    if (foreign.length > 0) {
      hints.push("请先关闭占用端口的其他程序，或调整 Vite/Tauri 的开发端口后再启动。");
    }
    if (killFailed.length > 0) {
      hints.push("请检查进程权限并手动结束本项目的旧进程后再启动。");
    }
    console.error(`${sections.join("\n")}\n${hints.join("\n")}`);
    process.exit(1);
  }
} catch (error) {
  // 查询端口失败时不要静默放过，避免带着冲突继续启动
  console.error(`检查端口 ${port} 失败：${error?.message ?? error}`);
  process.exit(1);
}
