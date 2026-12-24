# Windows 物理控制台登录前键鼠：候选方案

**未发布，仅在管理员明确授权并具备独立恢复通道的目标机器上手动验收。** 用户模式的 `auto-launch` 在 Windows 用户登录时运行；即使进程由任务计划提前启动，其会话/桌面也可能不是当前可接收输入的 Winlogon 安全桌面。普通 `SendInput` 不能跨越这个边界。

本分支仅在 Windows 上显式开启 `prelogin-service` 编译功能时包含预登录候选代码，默认版不变。它没有修改 Windows 密码、自动登录、UAC、Winlogon ACL 或安全注意序列策略。

## 安全边界

- 管理员必须明确部署一份独立受保护的程序及机器级配对配置。不能将 SYSTEM 服务指向下载目录、用户目录或常规自动更新目录。必须先验证安装包来源与哈希，再复制至管理员/SYSTEM 独占权限的机器级目录。候选程序只接受 Program Files 下的独立目录，要求目录、程序、配置文件都无重解析点，显式保护 DACL、所有者为 Administrators 或 SYSTEM，且只含这两个组的完整访问允许规则。
- 服务仅接受指定物理控制台处于未登录状态时的候选工作进程；WTS 查询失败、会话转移、存在已登录用户、窗口站/输入桌面不是预期目标全部拒绝。已经登录但锁屏及 UAC 不在范围内。
- 继承既有配对密钥的 Noise 会话认证，且仅接收预先授权的固定局域网 IP。无配对入口，预登录时不共享剪贴板、图片、文件，不提供远程路径、命令、进程启动、密码保存/读取或远程画面。限制为用户主动发送的输入事件。
- 受控工作进程由服务独立监督，工作进程不能创建子进程；服务退出时关闭其作业对象，避免遗留工作进程。登录后普通程序继续用原配置重连。普通退出/撤销配对不应被误认为撤销独立机器服务，需要管理员停用并清除独立授权。必须设计明确的撤销流程才能正式发行。
- 当前代码未在 Windows 物理控制台运行；Windows 目标的编译与策略单元测试并不证明安全桌面上的实际输入有效。服务不是自动登录，不处理 CTRL+ALT+DEL 安全注意序列。如果系统要求物理安全注意序列，仍需按照组织策略使用本地键盘或受支持的远程登录方式。

## 本地构建及验收（先用隔离测试机）

- 常规 Windows 版本：`cargo build --locked --release`（不包含实验服务）。
- 对候选做编译、测试：`cargo check --locked --target x86_64-pc-windows-msvc --features prelogin-service --tests`；在原生 Windows 环境 `cargo test --locked --features prelogin-service`。交叉编译仅检查类型和链接，不代表运行验证。
- 安装方案应验证 ACL、所有者、拒绝重解析点、固定二进制路径和签名/可信哈希；服务只允许管理员显式启用，先使用手动启动方式，不在常规更新时替换管理员服务。当前分支提供 [手动候选安装脚本](../scripts/install-prelogin-candidate.ps1)，必须传入可信构建 SHA-256、现有配对配置、源/目的固定内网地址与显式管理员确认。脚本拒绝覆盖既有服务，先保护目录与文件，安装失败回滚新建资源，仅注册手动启动服务，不会自动启动、退出登录或重启。实机验收前禁止改为自动启动。

发布/部署前最少验证以下真实情况（不重启生产服务器）：

1. 在隔离 Windows 机器建立正常配对、确认普通版本功能，并准备本地物理键鼠或其他独立恢复通道。使用测试帐号、测试密码、固定测试 IP；不要采集实际登录凭据或将其写入日志。
2. 服务手动启动，普通用户已登录时必须不接受预登录输入。退出至登录界面后，配对的 Mac 连接、跨屏、点击、输入测试密码并由 Windows 正常登录；未配对端、错误密钥、错误 IP 不应能控制。
3. 登录完成后确认服务工作进程停止、普通用户版自动启动并可继续键鼠/剪贴板/文件共享。不能出现卡住的修饰键、点击或遗留进程。验证网络断开、切换会话、服务停止、配置缺失或无权限时失败关闭，而不是继续接受输入。
4. 确认登录后的锁屏与 UAC 都不会获得预登录高权限输入。测试无法查询 WTS 状态、意外终止工作进程、重启服务及配对撤销。
5. 仅在以上通过、审核安装/撤销路径且拥有独立恢复通道后，才在隔离测试机上改成自动启动并进行真正的冷启动验收。最后再考虑 30.90 的维护窗口和正式发布。没有真实登录前输入证据，不能把候选当已修复。

参考：[Microsoft PowerToys Mouse Without Borders 的服务模式](https://learn.microsoft.com/en-us/windows/powertoys/mouse-without-borders)、[Windows 服务和交互会话隔离](https://learn.microsoft.com/en-us/windows/win32/services/interactive-services)、[Windows Desktops](https://learn.microsoft.com/en-us/windows/win32/winstation/desktops)、[SendInput](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput)。
