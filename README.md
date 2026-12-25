<!-- 头图和截图都由 docs/screenshots.ps1 生成，做法见「开发」一节。 -->

<p align="center">
  <img src="docs/images/banner.png" width="440" alt="GitSync" />
</p>

<p align="center">
  <strong>托盘常驻的本地 ⇄ GitHub 多仓库同步工具</strong><br />
  开机拉取 · 定时同步 · 退出推送 · 冲突时唤起你熟悉的编辑器
</p>

<p align="center">
  <img alt="version 0.1.0" src="https://img.shields.io/badge/version-0.1.0-2563EB?style=flat-square" />
  <img alt="platform: Windows 10 / 11" src="https://img.shields.io/badge/platform-Windows%2010%20%7C%2011-0EA5E9?style=flat-square" />
  <img alt="Rust 1.89+ · edition 2024" src="https://img.shields.io/badge/rust-1.89%2B%20%C2%B7%20edition%202024-EA580C?style=flat-square&logo=rust&logoColor=white" />
  <img alt="UI built with CPUI 0.4" src="https://img.shields.io/badge/UI-CPUI%200.4-8B5CF6?style=flat-square" />
</p>

<p align="center">
  <a href="#-功能">功能</a> · <a href="#-界面">界面</a> · <a href="#-快速开始">快速开始</a> ·
  <a href="#-两种同步方式">两种同步方式</a> · <a href="#-工作方式">工作方式</a> ·
  <a href="#-设置">设置</a> · <a href="#-进阶">进阶</a> · <a href="#-开发">开发</a>
</p>

<p align="center">
  <sub>下面是真实的界面，由界面代码离屏渲染；仓库和路径都是虚构的样例。</sub>
</p>

<p align="center">
  <img src="docs/images/overview-light.png" width="32%" alt="浅色主题：六个仓库全部已同步，顶部显示下一次自动同步的倒计时" />
  <img src="docs/images/conflict-light.png" width="32%" alt="拉取时产生冲突：列出冲突文件，可以唤起编辑器解决，或者放弃本次拉取" />
  <img src="docs/images/overview-dark.png" width="32%" alt="深色主题下的 GitSync 面板" />
</p>

## ✨ 功能

- **多个仓库，一个面板** —— 把文件夹拖进来就能添加。分支、状态、上次同步时间、下次自动同步的倒计时，一眼看全。
- **按你设置的间隔自动同步** —— 1 分钟到 24 小时。到点就触发，改了间隔立刻生效；每一次同步都写进日志，事后能核对。
- **开机拉取，退出推送** —— 启动 20 秒后先同步一遍；退出或关机前把该推的推上去，来不及的下次启动补推。
- **冲突交给你的编辑器** —— 拉取时产生冲突，一键唤起 Winc 或 VS Code 做三方合并；保存退出后自动继续变基并推送。
- **在列表里切换分支** —— 点一下分支名就能切到别的分支，本地和远程的都在，切过去立刻同步。有未提交的改动时先贮藏（stash）或提交。
- **两种同步方式** —— 提交模式只推你已经提交的内容；快照模式把改动自动提交为快照，适合笔记和配置文件。
- **不打扰，也不越界** —— 托盘常驻、单实例、开机自启动。自动同步全程非交互，每条 git 命令都有超时；不保存任何凭据；快照模式会拦下密钥和大文件。

## 📸 界面

面板从上到下：整体状态和下一次自动同步的倒计时、「立即同步」和「添加仓库」、仓库列表。点一行展开详情，右键出菜单，点分支名切换分支。关掉窗口后它留在托盘里，右键托盘图标可以立即同步、开关自动同步和开机启动。

<details>
<summary><b>更多截图：切换分支、仓库详情、同步中、添加仓库、设置、空状态</b></summary>
<br />

<table>
  <tr>
    <td align="center" width="33%"><img src="docs/images/branch-menu-light.png" alt="点分支名弹出的菜单：本地分支一组，远程分支一组；当前分支打勾" /><br /><sub><b>切换分支</b></sub></td>
    <td align="center" width="33%"><img src="docs/images/branch-menu-dirty-light.png" alt="有未提交的改动时：分支项全部变灰，顶部是可以一键贮藏改动的菜单项" /><br /><sub><b>有未提交改动时</b></sub></td>
    <td align="center" width="33%"><img src="docs/images/detail-light.png" alt="展开一个仓库：上次同步的结果、下次自动同步的时间，以及立即同步、在编辑器中打开、暂停自动同步等操作" /><br /><sub><b>仓库详情</b></sub></td>
  </tr>
  <tr>
    <td align="center" width="33%"><img src="docs/images/changes-light.png" alt="一个仓库正在推送，另一个网络不通、等待重试" /><br /><sub><b>同步中 · 等待重试</b></sub></td>
    <td align="center" width="33%"><img src="docs/images/add-light.png" alt="添加仓库对话框：检查分支、上游和远程地址，并选择同步方式" /><br /><sub><b>添加仓库</b></sub></td>
    <td align="center" width="33%"><img src="docs/images/settings-dark.png" alt="深色主题下的设置对话框" /><br /><sub><b>设置（深色）</b></sub></td>
  </tr>
  <tr>
    <td align="center" width="33%"><img src="docs/images/empty-light.png" alt="还没有仓库时的引导页" /><br /><sub><b>空状态</b></sub></td>
    <td align="center" width="33%"><img src="docs/images/conflict-dark.png" alt="深色主题下展开一个冲突的仓库" /><br /><sub><b>冲突详情（深色）</b></sub></td>
  </tr>
</table>

</details>

## 🚀 快速开始

### 环境要求

| 需要 | 说明 |
| --- | --- |
| Windows 10 / 11 | 目前只支持 Windows |
| [Git for Windows](https://git-scm.com/download/win) | GitSync 调用系统里的 `git`，自己不带 |
| Rust 1.89 或更新（MSVC 工具链） | 需要 [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/) 的「使用 C++ 的桌面开发」组件 |

### 构建并运行

```bash
git clone https://github.com/anylabrs/gitsync.git
cd gitsync
cargo run --release
```

首次构建要等几分钟。产物是单个可执行文件 `target\release\gitsync.exe`，复制到任何地方都能运行。

### 三步上手

1. **添加仓库** —— 点「添加仓库」，或者直接把文件夹拖进面板。GitSync 会先检查它是不是 git 仓库、有没有 `origin`、当前在哪个分支。
2. **选同步方式** —— 提交模式还是快照模式，见[两种同步方式](#-两种同步方式)。
3. **让它常驻** —— 关掉窗口它还在托盘里。想开机就同步，在设置里打开「开机自启动」。

> [!NOTE]
> GitSync 不保存任何凭据：HTTPS 仓库走 Git Credential Manager，SSH 仓库走 ssh-agent。自动同步时不会弹出登录窗口——凭据没准备好，这一次就记为「认证失败」，稍后重试；手动点「立即同步」时才允许凭据管理器弹窗。

## 🔀 两种同步方式

| | 提交模式（默认） | 快照模式 |
| --- | --- | --- |
| 适合 | 代码仓库 | 笔记、配置、写作 |
| 本地有未提交的改动 | 不碰。如果已跟踪的文件有改动、远程又有新提交，就先暂缓拉取，等你提交 | 自动提交为一个快照提交，然后推送 |
| 提交信息 | 你自己的 | `sync: 2026-12-25 10:30` |
| 安全检查 | — | `.env`、`*.pem`、`id_rsa*`、`credentials` 这类敏感文件名，以及超过 50 MB 的文件，命中就取消整个快照并提示 |

两种方式都只做变基（rebase），不产生合并提交；新写的、还没跟踪的文件不会被提交模式动到，在提交模式下也不会挡住拉取和切换分支。

## 🔄 工作方式

### 同步流程

```mermaid
flowchart LR
    A["① 预检<br/>仓库 · 分支 · 未完成的变基"] --> B["② 提交快照<br/>仅快照模式，先过安全检查"]
    B --> C["③ fetch<br/>算出领先 / 落后"]
    C --> D["④ 推送<br/>有本地提交才推"]
    D -->|被拒绝| E["fetch + 变基<br/>再推一次"]
    E --> D
    D --> F["⑤ 变基拉取<br/>落后于远程才拉"]
    F -->|冲突| G["唤起编辑器三方合并<br/>解决后继续变基并推送"]
    F -->|顺利| H["完成"]
    G --> H
```

### 什么时候同步

| 触发 | 时机 | 范围 |
| --- | --- | --- |
| 启动后 | 启动 20 秒后，等网络就绪 | 打开了「登录时同步」的仓库 |
| 定时 | 上一次同步之后，每隔 N 分钟 | 打开了「自动同步」的仓库 |
| 手动 | 点「立即同步」 | 面板、右键菜单、托盘菜单 |
| 退出前 | 托盘菜单「退出」 | 快照提交并补推，做完才退出 |
| 关机 / 注销 | Windows 会话结束 | 约 4 秒内尽力推送，来不及的下次启动补推 |

### 失败了怎么办

- **临时问题自动重试**：网络不通、认证失败、操作超时、git 被占用，按 30 秒 → 1 分钟 → 5 分钟 → 15 分钟 → 1 小时逐级放慢，但不会超过你设置的同步间隔。
- **需要你出面的问题停下等你**：冲突、路径不存在、不是 git 仓库、没有上游分支、缺少提交身份、安全检查拦截。仓库会标成「需要处理」，解决后自动恢复。
- **每一次同步都有记录**：`%LOCALAPPDATA%\GitSync\logs\gitsync.log` 里一次同步一行，写明触发原因、结果和耗时；切换分支、贮藏改动也各记一行。

### 冲突处理

1. 变基拉取时产生冲突，仓库标记「冲突 N 个文件」，并发一条系统通知。
2. 点「在编辑器中解决」，GitSync 按 `git mergetool` 的约定导出三方内容，逐个文件唤起编辑器。
3. 保存并关闭编辑器后，GitSync 检查冲突标记，然后 `git add`、继续变基、推送。
4. 不想现在处理？点「放弃本次拉取」，仓库回到拉取前的样子。

| 编辑器 | 三方合并 | 在编辑器中打开 |
| --- | --- | --- |
| Winc | ✅ `winc -w -m` | ✅ |
| VS Code | ✅ `code --wait --merge` | ✅ |
| Cursor | ✅ 沿用 VS Code 的参数 | ✅ |
| Windsurf | ✅ 沿用 VS Code 的参数 | ✅ |
| Zed · Qoder · Sublime Text | ➖ 只提示手动解决 | ✅ |
| 一个都没装 | — | 用资源管理器打开文件夹 |

### 切换分支

点列表里的分支名，选一个分支：

- **本地分支**，以及 `origin` 上还没有本地分支的**远程分支**——选它会新建同名本地分支并跟踪。列表是打开时现读的，远程分支来自上一次同步取回的结果。
- **切过去立刻同步一次**，新分支马上是最新的；有冲突照常提示。
- **有未提交改动时不能切换**，改到一半的内容不该跑到别的分支上。已跟踪的文件有改动时，菜单里可以一键「贮藏改动（stash）」，或者先提交。未跟踪的新文件在提交模式下不算，它们会原样留在工作区；快照模式会连它们一起提交成快照，所以同样算未提交改动——先点「立即同步」再切换。
- 同步中、拉取冲突、有未完成的变基时不能切换，分支名上悬停会说明原因。

离开当前分支时不会替它推送还没推的提交，切回来之后随同步推送。贮藏的改动不含未跟踪的新文件，用 `git stash pop` 恢复。

## 🧰 设置

| 设置 | 说明 | 默认 |
| --- | --- | --- |
| 定时自动同步 | 总开关 | 开 |
| 同步间隔 | 两次自动同步之间至少间隔多久，1 – 1440 分钟 | 60 分钟 |
| 登录时同步 | 启动后先同步一遍 | 开 |
| 退出时推送 | 退出或关机时提交并推送 | 开 |
| 开机自启动 | 在托盘运行，写入当前用户的注册表启动项 | 关 |
| 冲突时使用的编辑器 | 用于三方合并，以及「在编辑器中打开」 | 自动选择 |

每个仓库可以单独开关「定时自动同步」「登录时同步」「退出时推送」，右键菜单里还能暂停它的自动同步。

## 🔧 进阶

### 数据文件

都在 `%LOCALAPPDATA%\GitSync\` 下：

| 文件 | 内容 |
| --- | --- |
| `config.json` | 设置与仓库列表 |
| `state.json` | 每个仓库的状态、上次同步时间 |
| `logs\gitsync.log` | 运行日志，超过 1 MB 轮转为 `.1` |

### 环境变量

| 变量 | 作用 |
| --- | --- |
| `GITSYNC_HOME` | 换一套数据目录。单实例和托盘标识也会跟着隔离，所以可以和日常使用的实例同时运行 |
| `GITSYNC_GIT` | 指定 `git.exe` 的路径。不设的话依次找常见安装目录、`PATH`、注册表 |

### 命令行

| 命令 | 作用 |
| --- | --- |
| `gitsync` | 启动并打开面板 |
| `gitsync --autostart` | 登录自启动时用：不弹面板，直接进托盘 |
| `gitsync --version` | 打印版本 |

### 手动改配置

同步方式和别名目前只能在添加时选。要改的话，先退出 GitSync，打开 `config.json`，把该仓库的 `mode` 改成 `commit` 或 `snapshot`、`alias` 填显示名，再启动。

## 💻 开发

界面基于 [CPUI](https://github.com/DEEIX-AI/cpui) 0.4（面板、托盘、系统通知），同步全部通过系统里的 `git` 完成，配置和台账用 serde 读写。

| 模块 | 职责 |
| --- | --- |
| `src/app.rs` | 面板、对话框、托盘菜单、系统通知 |
| `src/engine.rs` | 同步流程与任务队列 |
| `src/scheduler.rs` | 启动同步、定时同步、失败重试 |
| `src/gitio.rs` | git 命令封装与输出解析 |
| `src/state.rs` | 仓库状态、重试退避、台账 |
| `src/config.rs` | 配置的读写与校验 |
| `src/editors.rs` | 编辑器检测与三方合并调用 |
| `src/autostart.rs` | 开机自启动 |
| `src/session_hook.rs` | 关机 / 注销时的会话钩子 |
| `src/log.rs` | 滚动日志 |
| `build.rs` | 构建时把程序图标（`resources/app.ico`）嵌进 exe |

```bash
cargo build      # 调试构建
cargo test       # 单元测试 + 用真实 git 跑的端到端测试，不需要联网
```

```bash
cargo test --release render_snapshots -- --ignored   # 离屏渲染界面，输出到 target/snapshots/
powershell -File docs/screenshots.ps1                # 转成 docs/images/ 下的 PNG，并合成头图
```

README 里的截图和 exe 的图标 `resources/app.ico` 都是这样生成的。

## 🧭 已知限制

- 还没有安装包，需要自己构建。
- 只在 Windows 11 上测试过。
- 界面目前只有中文。
- Zed、Qoder、Sublime Text 不支持三方合并，冲突时要手动解决。
- 快照提交信息里的时间固定按 UTC+8。
- 贮藏（stash）的改动目前只能在终端或编辑器里恢复（`git stash pop`）。

## 🤝 参与贡献

欢迎提 Issue 和 Pull Request。改动前跑一遍 `cargo test`，它会用真实的 git 起本地裸仓库做端到端验证。
