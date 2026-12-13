# mackeys

**三个键位习惯，一个二进制。** 在 Linux 上重写 Toshy 验证过的核心机制：
`evdev` 独占抓取全部键盘 → 上下文引擎（GUI / 终端分流）→ `uinput` 虚拟键盘吐出。

- 无托盘、无 GUI、无后台服务数据库——配置就是一个 TOML 文件
- GNOME/GNOME 之外全按 Plasma 6 Wayland 验证（GNOME/Hyprland 适配器接口留桩待实现）

```text
当前运行时依赖：Linux ≥ 6.x / 任一 Wayland 会话（推荐 KDE Plasma 6）
编译依赖：Rust stable（rustup / 发行版包皆可）
```

## Quickstart —— 三分钟上手

```bash
# 0. 前置：确认你在 input 组（macOS 无需 sudo 装驱动；权限问题 doctor 会提示）
groups | grep input   # 若无：sudo usermod -aG input $USER 后重新登录

# 1. 克隆并构建
git clone https://github.com/lovelock/mackeys && cd mackeys
cargo build --release

# 2. 一键安装（写配置模板 + systemd 用户单元 + KWin 焦点桥接脚本；
#    --takeover 会 disable 掉 Toshy 用户单元；其他 remapper 由 doctor 提示）
./target/release/mackeys setup --takeover

# 3. 启用并自检
systemctl --user enable --now mackeys
./target/release/mackeys doctor        # 期望 7 项全 [PASS]
```

## 立刻验证（30 秒即可试完）

| 动作 | 期待 |
|------|------|
| GUI 应用里按 Cmd+C、Cmd+V | 复制/粘贴（= 应用收到 Ctrl+C/V） |
| Cmd+Tab | 应用切换器（按住 Cmd 循环，松手确认，macOS 式） |
| Cmd+Space | KRunner 应用启动器 |
| 终端里 Cmd+C / Cmd+V | 终端复制/粘贴（= Ctrl+Shift+C/V，不误发 SIGINT） |
| 终端里按 **Caps** | **真 Ctrl**：SIGINT、tmux 前缀（Caps+B） |
| 物理左 Ctrl | 大写锁定切换 |
| 任意窗口 Caps+Space | 切换中文输入法（fcitx5/ibus），永不被拦截 |

> 记忆法：**物理 Caps 就是你的 Ctrl 键**（HHKB 手感）；macOS 的 Cmd 就是键盘上“空格旁”的那个 Alt。
> 所有键位一张大表在下方[键位表](#键位表默认即作者偏好)。

## 键位表（默认即作者偏好）

| 物理键 | 效果 |
|--------|------|
| Caps | 真 Left Ctrl（所有应用包括终端） |
| 物理左 Ctrl | CapsLock |
| Alt（空格旁） | Cmd：GUI 里按下去整个字母族全是 Ctrl 族 |
| Cmd+Tab / Cmd+Shift+Tab | Alt+Tab / Alt+Shift+Tab（sticky 循环，松手确认） |
| Cmd+` | Alt+`（同应用窗口切换） |
| Cmd+Space | Alt+Space → KRunner |
| Cmd+Q | Alt+F4 |
| Cmd+, | Ctrl+, |
| Cmd+←/→、Cmd+↑/↓ | Home/End、Ctrl+Home/End |
| Win(=Option)+Backspace/Delete | Ctrl+Backspace / Ctrl+Delete（删词） |
| Win+←/→ | Ctrl+←/→ |
| Cmd+H | 吞键（macOS 无等价的“隐藏应用”不落到应用） |

**终端分流的特殊处理**（窗口类自动识别：konsole/ghostty/kitty/alacritty/wezterm/foot…）：

| 组合 | 效果 |
|------|------|
| Cmd+C / V / X / … | Ctrl+Shift+C / V / X / …（终端复制粘贴） |
| Cmd+0..9 | Ctrl+0..9 |
| Cmd+←/→ | Ctrl+PageUp/PageDown |
| Caps（永远一样） | 真 Ctrl：SIGINT、tmux、`Ctrl+L` 清屏全按 Linux 原生语义 |

**守则**：`Ctrl+Space` 在任何上下文永远不会被拦截——它是你的中文输入法触发键。

## 配置 `~/.config/mackeys/config.toml`

默认值即作者偏好，TOML 是差分（没提到的项用默认）。完整可注释模板由 `setup` 生成。

```toml
[general]
kbtype_default = "windows"         # windows | apple
adapter = "auto"                   # auto | kwin | gnome | none | windows
# swap_caps_lctrl = true
# disable_builtins = ["cmd_tab"]   # 按内置 id 关闭（id 清单见 src/map/builtins.rs）
# exclude_devices = ["Gaming Keyboard"]   # 按名大小写不敏感子串排除

[targets]
# terminal_classes = ["konsole", "ghostty", "alacritty", "kitty", "wezterm", "foot",
#                     "org.wezfurlong.wezterm", "rio"]
# 窗口 class/name 的大小写不敏感子串匹配（都为空时回退 caption）；以 ! 开头表示排除

[launcher]
# cmd_space = "alt+space"          # 或 "meta+space"；"none" = 吞键

[[rules]]                          # 你的个人规则（用户规则 first-match-wins，排最前）
input = "cmd+w"
output = "ignore"                  # 或 "ctrl+..." / "alt+f4"
context = "gui"                    # gui | term | any
# apps = ["code", "vscodium"]      # 可选：窗口 class/name 子串过滤
```

用户规则永远优先于内置规则；同类内置规则按“app 限定 > 修饰键更多”选择最具体的一条，
因此 VSCode 的 Cmd+反引号不会被通用的 Cmd+反引号规则遮蔽。

## 日常命令

| 命令 | 说明 |
|------|------|
| `mackeys status` / `start` / `stop` | systemd 单元控制 |
| `mackeys doctor` | 逐项环境自检（PASS/FAIL + 修复建议）|
| `mackeys devices` | 当前设备清单 + 是否被接管 |
| `mackeys dump` | 打印编译后的规则表（用户规则优先，内置按具体度解析） |
| `mackeys setup` | 幂等重跑（升级 / 改配置后用来重装工件） |
| `mackeys uninstall` | 反向卸载（顺序：停单元→卸 kwin 脚本→删 unit） |

## VSCode 混合应用（编辑器 + 内嵌终端）

VSCode 这类窗口有两个"焦点层"，键位层面无法感知你人在编辑器还是终端——Toshy 的解法是让 **VSCode 自己**按 `when: terminalFocus` 区分。`mackeys setup` 会自动完成（也可用 `mackeys vscode` 单独重跑）：

- 写入 `~/.config/{Code | Code - OSS | VSCodium}/User/keybindings.json` 的**标记注释块**：
  - 终端内 **Ctrl+C = 有选区则复制，否则发 SIGINT**（即 macOS 语义）
  - Ctrl+V 粘贴、Ctrl+R 反查历史、Ctrl+L 清屏、Ctrl+Shift+Backspace 删行、Ctrl+Alt+Backspace 删词
- 写入 `settings.json` 的 `terminal.integrated.commandsToSkipShell`（保 Cmd+B 的侧栏开关在终端内不被 shell 吃掉）
  - 若该键已存在，`setup` 不覆盖、不重复写入；请自行把 `workbench.action.toggleSidebarVisibility` 合入原数组
- mackeys 端内置 **vsc 规则族**（按窗口类自动生效）：Cmd+`→Ctrl+`（切换内嵌终端）、Cmd+.→Ctrl+.、Cmd+Shift+`→新终端

**撤销**：`mackeys vscode --revert` 一键移除两个 json 里的标记块（仅删标记区，不碰用户自己的条目）；或手动删除 keybindings.json / settings.json 里 `// mackeys: vscode-integration` 包裹的区块。`setup --no-vscode` 可跳过注入。

## 疑难排查

常见失败场景与对策（都是 doctor 会直接提示的）：

| doctor 提示 | 原因 | 处理 |
|-------------|------|------|
| uinput mode ... needs udev rule | `/dev/uinput` 权限不足 | `sudo usermod -aG input $USER` 重新登录，或加 udev 规则 |
| kwin adapter: script NOT loaded | KWin 已被手动 unload / 资源锁没拿到 | 重跑 `mackeys setup`；或 `systemctl --user restart mackeys` |
| no conflicting remappers FAIL | toshy/keyd/xremap 还在运行 | `systemctl --user stop --now <unit>` 后重试 |
| 键位行为和 README 不符而 doctor 全绿 | 用户规则/内置规则冲突 | `mackeys dump` 对照 first-match 顺序 |

### 卡键诊断

怀疑按键卡住时，先不要拔键盘或重启服务，直接抓最近的诊断日志：

```bash
journalctl --user -u mackeys -n 300 --no-pager \
  | grep -E 'keyboard state divergence|latched key state|released outputs'
```

诊断日志每 1 秒对比内核真实按键状态与引擎内部状态。告警里包含 `physical_held`、`stale_mods`、
`untracked_mods`、完整 `DeviceState`，以及最近 32 个按键事件的 `键码:值@距今毫秒` 历史；通过拔插或重启
恢复时，`device shutdown` / `teardown` 日志也会带上这份快照。

事件完整性（v0.4.8 起）：reader 自己解析原始 evdev 事件，不再依赖 evdev crate 的 SYN_DROPPED 补偿
（它在非阻塞 fd 上会静默丢掉补偿事件，表现为"内核认为键已抬起、引擎永远按住"）。内核每次注入
`SYN_DROPPED` 时，用 `EVIOCGKEY` 对"已经投递给引擎的键态"做差分，把丢掉的 press/release 按原顺序补回，
日志形如 `evdev SYN_DROPPED: recovered lost key events from kernel state`。

单事件丢失（v0.4.9 起）：实测内核键态已经变化，但 reader 的事件流偶尔会缺一个 press 或 release（且没有
`SYN_DROPPED`）。这两种情况都能在事件边界上被确定性识别，并原地修复：

- 收到 release 却从未见过对应 press → 说明 press 丢了，在该帧补发 press+release，字符按原位置补回；
- 收到 press 但引擎认为该键仍按着 → 内核不会在按下状态重复发 press，说明 release 丢了，先补发 release
  再转发 press，立刻解除粘滞并保住该字符（不必等下面的静默兜底）。

两条规则都只依赖事件流本身，不采样内核快照，因此不会提前释放任何按键；grab 时就已按住的键会被单独
记录，不会因为"没见过 press"而被误补出字符。

粘滞释放（v0.4.10 起）：reader 每 100ms 在**排空设备事件后**读一次 `EVIOCGKEY`；对"引擎认为按下、
内核明确报告抬起"的键立即补发 release（日志 `kernel key state is up; releasing stuck keys`）。这条路径
只补 release、从不补 press，内核仍按着的键永远不会被释放；唯一竞争情形是真实 release 已经在环形缓冲里，
此时补发的 release 先到，随后到达的真实 release 被吞掉，不会重复。

最后一道兜底：只有该设备 **≥2.5 秒没有任何按键事件**，且内核键态**连续 4 次采样都为空且完全一致**时，
才会把引擎里残留的按键全部释放（日志 `reconciled latched key state`）。这保证正常打字（包括按住不放、
自动重复、事件仍在管线中）永远不会被误释放。

## 卸载

```bash
mackeys uninstall
```

会停掉单元、卸 KWin 脚本、删 unit 文件；配置留在 `~/.config/mackeys/`（如需彻底清除手动删除该目录）。

## 架构

```
src/
  types     — Act / Out / Combo / Rule / RuleSet（全部 pub 接口的基石）
  engine/   — 纯函数键位引擎（Act → Vec<Out>；无设备依赖，完全可单测）
  daemon/   — evdev 读者线程 + engine + uinput sink；每设备独立 Keystate；kbd 热插拔
  map/      — token DSL（cmd/opt 角色别名解析）+ 初始化内置表（GUI + Terminal 两语义）
  adapters/ — 可替换组件：【FocusSource trait】 + 注册表；v1 kwin/none；gnome/windows 接口预桩
  setup/    — setup / doctor / uninstall / service 生成
```

**License**：MIT。规格/决策日志归档在 `docs/superpowers/`（specs + plans）。
