# Levitaire 快速开始指南

## 5 分钟快速上手

### 前提条件

- Windows 10 / 11（x64）
- [Rust](https://rustup.rs/) 1.89+，MSVC 工具链（下限由 `tauri-plugin-notification` → `notify-rust 4.18` 决定）
- [Node.js](https://nodejs.org/) 20.19+ 或 22.12+（使用 npm，Node 自带）
- Visual Studio C++ 生成工具（MSVC）
- WebView2 运行时（Windows 10 / 11 一般已自带；缺失时安装包会静默下载，源码开发需先自行安装）

> 无需单独安装 Tauri CLI：`npm install` 已包含 `@tauri-apps/cli`，统一走 `npm run tauri`。

### 第一步：安装环境

**1. 安装 Visual Studio Build Tools**
- 下载地址: https://visualstudio.microsoft.com/visual-cpp-build-tools/
- 选择"使用 C++ 的桌面开发"工作负载（含 Windows SDK）

**2. 安装 Rust**
- 下载并运行 https://rustup.rs/ 的 `rustup-init.exe`（Windows 安装包，不要用 `sh.rustup.rs` 那条 Unix 命令）
- 工具链保持默认的 `stable-x86_64-pc-windows-msvc`
- 装完重开终端，用 `rustc --version` 确认版本不低于 1.89

**3. 安装 Node.js**
- 下载地址: https://nodejs.org/（选 20.19+ 或 22.12+ 的 LTS 版本）
- 装完用 `node --version` 确认

### 第二步：获取代码

```bash
git clone https://github.com/kegehe/levitaire.git
cd levitaire
```

### 第三步：安装依赖

```bash
# 安装前端依赖（其中已包含 @tauri-apps/cli）
npm install
```

### 第四步：运行项目

```bash
# 开发模式运行（不要用 cargo tauri dev）
npm run tauri dev
```

Vite 开发服务器固定运行在 `http://localhost:1420`（`strictPort`）。

### 第五步：测试功能

1. 程序启动后，屏幕右下角出现悬浮球，系统托盘出现图标
2. 打开任意文本编辑器（如记事本）
3. 输入一些文字并用鼠标拖选
4. 松开鼠标后，工具栏会自动出现在选中文字下方
5. 点击"复制"按钮，文字即进入剪贴板；也可试"搜索""二维码"等按钮（"翻译""优化"需先在设置页配置 AI API Key，否则提示"请先配置 AI"）
6. 点击工具栏外部或按 `Esc` 收起工具栏

---

## 项目结构概览

```
levitaire/
├── index.html              # 前端入口页面（Vite 入口，在仓库根目录）
├── src/                    # 前端代码（React + TypeScript + Vite）
│   ├── main.tsx / App.tsx  # 入口与多窗口路由
│   ├── components/         # 悬浮球、工具面板、设置页等通用组件
│   ├── tools/              # 各工具组件，registry.ts 为工具注册表
│   ├── constants/ hooks/ utils/ test/
│   ├── styles/             # 主题与设计 token
│   └── types.ts
├── src-tauri/              # Rust 后端
│   ├── src/                # 源代码
│   ├── Cargo.toml          # Rust 依赖
│   ├── tauri.conf.json     # Tauri 配置
│   └── tauri.bundle.conf.json # 发版叠加配置
├── scripts/                # 发版与辅助脚本
└── docs/                   # 文档
```

---

## 核心功能说明

### 1. 文字选择检测

程序通过以下方式检测文字选择：

- **全局鼠标钩子**: 监听鼠标释放事件
- **UI Automation**: 获取选中的文字和位置
- **剪贴板监听**: 备用方案，通过模拟 Ctrl+C 获取文字

### 2. 悬浮工具栏

工具栏特性：
- 自动出现在选中文字下方（取不到选区位置时落在鼠标下方）
- 弹出与切换带动画效果
- 点击工具栏外部或按 `Esc` 自动隐藏
- 文字工具按钮可在设置页自定义启用与排序

### 3. 文字工具

工具栏上的按钮（均可在设置页单独启用 / 排序）：

- **复制**: 将选中文字复制到剪贴板
- **搜索**: 用必应 / Google / 百度 / DuckDuckGo / 搜狗 搜索选中文字（默认必应，可切换）
- **翻译 / 优化**: 调用 AI 翻译、润色、正式化、简洁化（需在设置页配置 API Key）
- **文本转换**: 大小写转换、Base64 编解码、中文与 Unicode 互转、简繁转换
- **编辑处理**: 按行去重、自动编号、MD5 摘要、字符统计、按类型批量清除
- **二维码 / 朗读**: 选中文字转二维码；用 Windows 内置语音合成朗读

---

## 常见问题

### Q: 程序无法启动？

**检查清单:**
1. 确保安装了 Rust（1.89+，MSVC 工具链）和 Node.js（20.19+ / 22.12+）
2. 确保安装了 Visual Studio Build Tools 与 Windows SDK
3. 确保已执行 `npm install` 安装前端依赖
4. 确认用的是 `npm run tauri dev`（不是 `cargo tauri dev`）
5. 检查杀毒软件是否拦截

> 程序本身不需要管理员权限。只有当目标应用以管理员身份运行时，才需要同样以管理员身份启动 Levitaire，否则读不到它的选中文字。

### Q: 编译时出现错误？

**可能原因:**
1. Rust 版本过低 - 运行 `rustup update` 更新到 1.89+
2. 缺少依赖 - 运行 `npm install` 安装前端依赖
3. Windows SDK 缺失 - 安装 Visual Studio Build Tools

### Q: 工具栏不显示？

**可能原因:**
1. 「文字工具栏」未启用 - 在悬浮球展开的工具面板里确认已开启
2. 程序未运行 - 检查系统托盘图标
3. 目标应用不支持 - 尝试在记事本中测试
4. 目标应用以管理员身份运行 - 需同样以管理员身份启动 Levitaire

### Q: 在某些应用中无法获取文字？

**解决方案:**
1. 检查应用是否支持 UI Automation
2. 尝试使用剪贴板模式（自动降级）
3. 查看日志文件了解详细错误

---

## 下一步

### 阅读文档

- [架构设计文档](architecture-design.md) - 了解系统架构
- [开发指南](developer-guide.md) - 了解开发细节

### 尝试开发一个新工具

1. 阅读 [工具开发指南](developer-guide.md#工具开发)
2. 在 `src/tools/registry.ts` 登记你的工具
3. 在 `src/tools/<your-tool>/` 实现组件，按需在 `src-tauri/src/commands/` 下添加后端命令
4. 运行 `npm run test` 与 `cargo test --manifest-path src-tauri/Cargo.toml` 验证

### 参与贡献

1. 查看 [开发指南](developer-guide.md) 了解代码组织
2. 选择一个 Issue 开始
3. 提交 Pull Request（提交前请通过 `npm run typecheck && npm run lint && npm run test` 与 `cargo test --manifest-path src-tauri/Cargo.toml`）

---

## 获取帮助

- **GitHub Issues**: https://github.com/kegehe/levitaire/issues
- **讨论区**: 参与社区讨论

---

## 相关资源

### 官方文档

- [Rust 官方文档](https://doc.rust-lang.org/)
- [Tauri 官方文档](https://tauri.app/)
- [windows-rs 文档](https://microsoft.github.io/windows-rs/)

### 学习资源

- [Rust 程序设计语言](https://kaisery.github.io/trpl-zh-cn/)
- [Tauri 教程](https://tauri.app/start/)

---

**提示**: 如果遇到问题，请查看日志输出，其中包含详细的错误信息。

**祝你使用愉快！** 🎉
