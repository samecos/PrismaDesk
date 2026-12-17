# PrismaDesk 分派卡 · 2026-12-17

[评估与先后顺序](README.md) · [可筛选分派表](tasks.csv) · [实验记录与复核脚本](verification.md)

本次以 `19ca2ee` 为基准。卡片按主维度归档，涉及多个维度的工作只计一次。编号固定，优先级可调。P0 表示建议先处理再开放所涉场景，P1 表示下一轮稳定性与体验改进，P2 表示基础稳定后再投入。

**证据读法**　复现指在指定函数、内存或回环环境观察到结果。实测指有局部性能数据。静态指代码路径成立，用户侧症状仍需复核。所有未注明实测的阈值均为建议验收条件。前置项指建议合并顺序，可以提前写测试。

**交接方式**　按编号复制整张卡，附上 [统一交付要求](README.md#handoff)。源文件链接使用本次行号，同名文件以链接内的目录为准。后续版本先搜索同名函数和调用者。

## 功能 · 12 项

先保证指令送达指定主机。应用模式、独立宿主和移动端要分别验收。

[F01](#f01) · [F02](#f02) · [F03](#f03) · [F04](#f04) · [F05](#f05) · [F06](#f06) · [F07](#f07) · [F08](#f08) · [F09](#f09) · [F10](#f10) · [F11](#f11) · [F12](#f12)

<a id="f01"></a>

### F01　让局域网宿主按序交付每条可靠消息

**P0**　｜　[复现](verification.md#observed)　｜　传输与桌面宿主　｜　AI 可离线　｜　前置 无

**触发与影响**　桌面直连用 Fed 入口。把三次关键帧请求按 2→1→3 送入，该入口只交出 1、3，发送队列已清空。第 2 条留在另一个入口的队列里。键位释放和模式切换也使用这类可靠消息。

**建议改法**　让两种入口共用有序交付逻辑。Fed 取下一包前先排空待交付事件，保留共享 UDP 套接字的单一读取者。补业务入口测试。

**验收条件**　回环输入 2→1 后无需再来新包即可收到 1、2。追加 3、重复包和 64 条乱序，逐条只交付一次，确认后发送队列归零。Socket 入口保持通过。

**代码定位**　[`agent.rs:608-625`](../../crates/desktop-client/src/host/agent.rs#L608-L625) · [`session.rs:693-707`](../../crates/desktop-client/src/host/session.rs#L693-L707) · [`punch_transport.rs:1752-1757`](../../crates/net-p2p/src/punch_transport.rs#L1752-L1757) · [`punch_transport.rs:2121-2170`](../../crates/net-p2p/src/punch_transport.rs#L2121-L2170) · [`lib.rs:1045-1066`](../../crates/net-p2p/src/lib.rs#L1045-L1066)

<a id="f02"></a>

### F02　同一设备重启后继续注册

**P0**　｜　[复现](verification.md#observed)　｜　宿主与信令　｜　AI 可离线，平台复核存储　｜　前置 无

**触发与影响**　同一内存注册表里，独立 Windows 宿主和唤醒节点首次注册、复用身份都成功，重新构造后沿用设备号均失败。唤醒客户端也为固定后缀的设备号逐次生成身份，后者为静态发现。已保存身份的桌面宿主不在复现范围内。

**建议改法**　独立宿主和节点分别提供受保护的持久身份，启动时先读取。唤醒请求和 FFI 句柄由调用方复用稳定身份并处理并发。保留服务端校验，设计旧设备的显式轮换和恢复流程。

**验收条件**　临时存储和同一测试注册表中，首次、重启、句柄重建、二次模拟唤醒都成功。其他身份沿用同号仍被拒绝。覆盖首次升级、存储损坏和用户确认轮换，不打印任何凭据。

**代码定位**　[`session_runner.rs:1856-1874`](../../crates/host-win/src/session_runner.rs#L1856-L1874) · [`lib.rs:185-204`](../../crates/wake-buddy/src/lib.rs#L185-L204) · [`wake_client.rs:365-375`](../../crates/client-core/src/wake_client.rs#L365-L375) · [`ffi.rs:411-435`](../../crates/client-core/src/ffi.rs#L411-L435) · [`signaling.rs:478-524`](../../crates/serverd/src/signaling.rs#L478-L524) · [`signaling.rs:656-689`](../../crates/serverd/src/signaling.rs#L656-L689)

<a id="f03"></a>

### F03　广播剪贴板逐台执行 Off 策略

**P0**　｜　静态　｜　桌面会话策略　｜　AI 可离线　｜　前置 无

**触发与影响**　自动同步逐台判断，手动推送和粘贴只先看活动会话，再通过通用接口广播。另一台已选 Off 时仍有入队路径，提示直接按会话数报成功。

**建议改法**　抽出逐目标分发函数，统一使用受策略和长度检查的发送接口。合成粘贴按键只给允许且入队成功的目标。区分已排队、跳过与失败。

**验收条件**　用内存替身模拟允许、Off、断连三台，轮换活动标签。手动推送、自动同步、粘贴、超限图片均按各自策略，Off 收到零载荷和零合成粘贴，提示数量与队列一致。

**代码定位**　[`ui.rs:1012-1019`](../../crates/desktop-client/src/ui.rs#L1012-L1019) · [`ui.rs:1035-1087`](../../crates/desktop-client/src/ui.rs#L1035-L1087) · [`ui.rs:1479-1489`](../../crates/desktop-client/src/ui.rs#L1479-L1489) · [`ui.rs:3502-3538`](../../crates/desktop-client/src/ui.rs#L3502-L3538) · [`session.rs:2233-2240`](../../crates/client-core/src/session.rs#L2233-L2240) · [`session.rs:2275-2286`](../../crates/client-core/src/session.rs#L2275-L2286)

<a id="f04"></a>

### F04　关闭标签或切换卫星窗时保持输入目标

**P0**　｜　静态　｜　桌面输入与窗口　｜　AI 模拟，Windows 多窗复核　｜　前置 无

**触发与影响**　A、B、C 中选中 B 后移除 A，索引 1 仍合法却指向 C。卫星窗焦点只更新各自屏号，系统组合键分发仍依据主标签索引。多主机操作时存在错投风险。

**建议改法**　用稳定会话标识和当前焦点窗口决定目标，删除前序项后重定位。旧目标收到释放事件，焦点归属不明时暂停控制。广播仍需用户明确启用。

**验收条件**　A 断开后 B 保持活动。聚焦 C 的卫星窗时组合键只到 C。按住修饰键切窗、失焦、关闭活动标签后无卡键，未开启广播时其他会话零输入。

**代码定位**　[`ui.rs:970-991`](../../crates/desktop-client/src/ui.rs#L970-L991) · [`ui.rs:1347-1397`](../../crates/desktop-client/src/ui.rs#L1347-L1397) · [`ui.rs:1554-1560`](../../crates/desktop-client/src/ui.rs#L1554-L1560) · [`ui.rs:3515-3527`](../../crates/desktop-client/src/ui.rs#L3515-L3527)

<a id="f05"></a>

### F05　应用窗口不可用时禁止退回整屏

**P0**　｜　静态　｜　Windows 采集与会话　｜　AI 模拟，隔离双机复核　｜　前置 无

**触发与影响**　桌面宿主把 SeamlessApp 选为主屏。独立宿主找不到窗口会选沙盒屏或显示器 0，窗口捕获分支也以显示器 0 为源。若客户端请求应用模式，画面范围可能超出所选应用。未观察到实际外发。

**建议改法**　先在两种宿主的初始请求和模式切换处明确拒绝未实现的应用捕获，停止旧轨，提示原因。完整 WGC 窗口、菜单和进程音频支持另立后续项目。

**验收条件**　覆盖没有窗口、窗口销毁、捕获失败、旧端请求，拒绝后收不到桌面帧或系统音频。双机用两种测试图区分目标窗口和背景，应用画面不得含背景标识，切回桌面需显式选择。

**代码定位**　[`session.rs:930-937`](../../crates/desktop-client/src/host/session.rs#L930-L937) · [`session.rs:1078-1086`](../../crates/desktop-client/src/host/session.rs#L1078-L1086) · [`session.rs:1214-1251`](../../crates/desktop-client/src/host/session.rs#L1214-L1251) · [`session_runner.rs:1042-1058`](../../crates/host-win/src/session_runner.rs#L1042-L1058) · [`capture_dxgi_wgc.rs:2524-2536`](../../crates/host-win/src/capture_dxgi_wgc.rs#L2524-L2536)

<a id="f06"></a>

### F06　禁止独立宿主把测试码流当生产回退

**P1**　｜　静态　｜　Windows 独立宿主　｜　AI 模拟，非 NVENC 设备复核　｜　前置 无

**触发与影响**　独立宿主缺少 DXGI 或 NVENC 时可进入合成采集或测试编码。该编码器生成不可解码载荷，安装脚本默认未强制硬件编码。桌面版另有 MF 路径。

**建议改法**　测试后端只能在显式测试模式启用。生产优先使用可解码回退，无法编码时返回具体失败。只用显式 CLI 参数覆盖文件，初建与重配轨都检查后端。

**验收条件**　模拟驱动缺失和重配失败，客户端要么解出真实首帧，要么得到明确错误，生产零合成载荷。仅文件配置帧率和硬件要求时不被 CLI 默认值改写。

**代码定位**　[`session_runner.rs:857-871`](../../crates/host-win/src/session_runner.rs#L857-L871) · [`session_runner.rs:907-931`](../../crates/host-win/src/session_runner.rs#L907-L931) · [`session_runner.rs:2250-2255`](../../crates/host-win/src/session_runner.rs#L2250-L2255) · [`encode_nvenc.rs:2208-2229`](../../crates/host-win/src/encode_nvenc.rs#L2208-L2229) · [`main.rs:144-160`](../../crates/host-win/src/main.rs#L144-L160) · [`install-windows-host.ps1:145-152`](../../scripts/install-windows-host.ps1#L145-L152)

<a id="f07"></a>

### F07　虚拟屏按驱动回执和实际输出逐屏确认

**P1**　｜　静态　｜　Windows 显示与 IDD　｜　AI 模拟，Windows IDD 复核　｜　前置 无

**触发与影响**　双工命令已有结果校验，但请求号为 0 或缺失时会跳过匹配，旧管道写入可被折成成功。DXGI 映射会重读系统拓扑，GDI 路径仍可追加临时虚拟屏。

**建议改法**　区分命令已写、驱动已确认、系统已出现、可采集四步。新协议使用非零请求号并核对操作和显示器，旧驱动只能报告未确认。GDI 和 DXGI 核验同一输出身份后再交给输入与视频。缩屏前核对虚拟屏归属，保护会话开始前已存在的屏。

**验收条件**　模拟错号、0、超时、旧管道、系统迟到和根本未出现。没有可采集输出时不宣告成功。多屏只降级失败屏，断开回收未确认的本次创建请求。缩屏和断开均保留预存屏。

**代码定位**　[`idd_client.rs:108-132`](../../crates/host-win/src/idd_client.rs#L108-L132) · [`idd_client.rs:184-215`](../../crates/host-win/src/idd_client.rs#L184-L215) · [`virtual_display.rs:1005-1035`](../../crates/host-win/src/virtual_display.rs#L1005-L1035) · [`win.rs:754-808`](../../crates/desktop-client/src/host/win.rs#L754-L808) · [`ControlPipe.cpp:565-575`](../../drivers/prismadesk-idd/ControlPipe.cpp#L565-L575) · [`display_reconciler.rs:229-237`](../../crates/host-win/src/display_reconciler.rs#L229-L237) · [`virtual_display.rs:1181-1195`](../../crates/host-win/src/virtual_display.rs#L1181-L1195)

<a id="f08"></a>

### F08　设备页接入唤醒并汇总多种方式的结果

**P2**　｜　静态　｜　唤醒与桌面设备页　｜　AI 可离线　｜　前置 [F02](#f02)

**触发与影响**　主控收到离线信息后主要显示连接错误。服务端可继续尝试其他唤醒方式，客户端看到首个 Failed 就结束监听，容易把某一路失败当作整次失败。

**建议改法**　保留结构化离线原因。设备页由用户主动触发唤醒，分开记录每种方式的结果，区分已提交、等待上线、已上线、超时，支持取消及去重。

**验收条件**　仅用模拟节点。第一路失败第二路成功、延迟上线、全部失败、重复点击、取消各有确定终态。只在观察到宿主上线后提供连接，不发实际唤醒包。

**代码定位**　[`session.rs:1260-1275`](../../crates/client-core/src/session.rs#L1260-L1275) · [`viewer.rs:1140-1146`](../../crates/desktop-client/src/viewer.rs#L1140-L1146) · [`wake_client.rs:408-445`](../../crates/client-core/src/wake_client.rs#L408-L445) · [`signaling.rs:1495-1516`](../../crates/serverd/src/signaling.rs#L1495-L1516)

<a id="f09"></a>

### F09　让 Flutter 在 Android 真机显示远端首帧

**P2**　｜　静态　｜　Flutter 与原生桥接　｜　Android 真机，AI 补契约测试　｜　前置 无

**触发与影响**　仓库中的 Flutter 主要是界面和绑定。nativeTextureId 有声明和显示分支，未查到赋值。原生内核有视频回调，Dart 绑定未接入，平台 Runner 未跟踪。模拟联网数据不能证明有画面。

**建议改法**　建议先做 Android 纵向样例。补可重建的 Runner、原生回调到解码纹理的注册与释放。产品构建缺引擎时显式失败，预览仅手动开启。同步核对 Rust、C、Dart 和事件模型。

**验收条件**　干净检出可构建。连接测试宿主能显示变化的帧号和输入回显。旋转、退后台、重连和销毁后无旧纹理。缺少引擎不显示模拟在线，iOS 单独验收。

**代码定位**　[`main.dart:32-61`](../../client-flutter/lib/main.dart#L32-L61) · [`remote_desktop_screen.dart:350-366`](../../client-flutter/lib/screens/remote_desktop_screen.dart#L350-L366) · [`prismadesk_ffi.dart:144-232`](../../client-flutter/lib/ffi/prismadesk_ffi.dart#L144-L232) · [`ffi.rs:694-714`](../../crates/client-core/src/ffi.rs#L694-L714) · [`prismadesk_client.h:324-328`](../../crates/client-core/include/prismadesk_client.h#L324-L328) · [`PrismaAndroidDecoderPlugin.kt:80-91`](../../native-render/android-mediacodec/PrismaAndroidDecoderPlugin.kt#L80-L91)

<a id="f10"></a>

### F10　让首次部署说明与安全测试入口一致

**P1**　｜　静态　｜　发布工程与文档　｜　AI 可离线　｜　前置 无

**触发与影响**　README 把会操作真实桌面的全量测试放在快速开始，唤醒节点参数也已过期。安装脚本已用计划任务和 --server，指南仍称参数不符。架构页写 22 字节视频头和 64 包窗口，代码为 34 和 65,536。

**建议改法**　快速开始改为默认仅主控、明确开启受控、双机前置条件和离线检查。列清计划任务与桌面服务的差别、系统改动、默认端口与部署映射、真实支持矩阵。补 CLI 帮助和文档参数检查。

**验收条件**　新环境仅照安全段可完成编译和离线验证。真机命令单独标注。参数与 CLI、协议常量、Compose 对齐，不把 TCP 端口描述为 TLS，预览和硬件声明均有验证条件。

**代码定位**　[`README.md:64-68`](../../README.md#L64-L68) · [`README.md:101-116`](../../README.md#L101-L116) · [`AGENT_GUIDE.md:128-130`](../../docs/AGENT_GUIDE.md#L128-L130) · [`install-windows-host.ps1:158-172`](../../scripts/install-windows-host.ps1#L158-L172) · [`main.rs:55-63`](../../crates/wake-buddy/src/main.rs#L55-L63) · [`ARCHITECTURE.md:44-58`](../../docs/ARCHITECTURE.md#L44-L58) · [`video.rs:126`](../../crates/proto/src/video.rs#L126) · [`crypto.rs:42-45`](../../crates/net-p2p/src/crypto.rs#L42-L45) · [`ci.yml:18-85`](../../.github/workflows/ci.yml#L18-L85)

<a id="f11"></a>

### F11　区分音频播放、静音占位和编解码支持

**P2**　｜　静态　｜　跨平台音频　｜　macOS 与 Windows 设备　｜　前置 [E04](#e04)

**触发与影响**　非 Windows 桌面播放器使用虚拟输出，Opus 包直接跳过。macOS 宿主沿用默认音频接口，仅看播放计时或已连接状态无法判断是否有声。

**建议改法**　先按采集、播放、编码分别公布能力，不能输出时禁用并说明原因。先实现 macOS PCM 采集和播放，再单独协商 Opus，保留 PCM 互通。

**验收条件**　使用标有时间码的合成音源，分别验证可听输出、静音、无输出设备、旧端 PCM 和不支持的 Opus。每端报告真实后端和匀速播放偏差，虚拟输出不计通过。

**代码定位**　[`audio_out.rs:617-633`](../../crates/desktop-client/src/audio_out.rs#L617-L633) · [`audio_out.rs:650-660`](../../crates/desktop-client/src/audio_out.rs#L650-L660) · [`macos.rs:13-19`](../../crates/desktop-client/src/host/macos.rs#L13-L19) · [`backend.rs:326-344`](../../crates/desktop-client/src/host/backend.rs#L326-L344) · [`ui.rs:933-944`](../../crates/desktop-client/src/ui.rs#L933-L944)

<a id="f12"></a>

### F12　未支持的文件剪贴板不得清空本机内容

**P1**　｜　静态　｜　Windows 剪贴板　｜　AI 模拟，隔离 Windows 复核　｜　前置 无

**触发与影响**　协议有文件清单，Windows 写入函数先清空剪贴板，再对 FileDropOffer 不做写入并返回成功。如该类型到达实写路径，旧内容可能消失。没有证据表明普通桌面操作已支持传输文件。

**建议改法**　在任何系统写操作之前验证格式和可写数据，不支持时返回明确结果并保留原内容。真正文件传输另行设计，勿用文件名清单冒充传输成功。

**验收条件**　假剪贴板预置字符串，文件清单及无效图片不会调用清空或写入。正常文本、HTML、PNG 和回声抑制保持通过，真实系统仅在隔离桌面复核。

**代码定位**　[`input_audio.rs:216-232`](../../crates/proto/src/input_audio.rs#L216-L232) · [`clipboard_win.rs:899-907`](../../crates/host-win/src/clipboard_win.rs#L899-L907) · [`clipboard_win.rs:1214-1227`](../../crates/host-win/src/clipboard_win.rs#L1214-L1227) · [`clipboard_win.rs:1256-1265`](../../crates/host-win/src/clipboard_win.rs#L1256-L1265) · [`ui.rs:1574-1583`](../../crates/desktop-client/src/ui.rs#L1574-L1583) · [`session.rs:1169-1172`](../../crates/desktop-client/src/host/session.rs#L1169-L1172) · [`win.rs:837-841`](../../crates/desktop-client/src/host/win.rs#L837-L841)

## 性能 · 8 项

先解决丢帧与等待，再比较相同硬件、相同画质下的性能。

[S01](#s01) · [S02](#s02) · [S03](#s03) · [S04](#s04) · [S05](#s05) · [S06](#s06) · [S07](#s07) · [S08](#s08)

<a id="s01"></a>

### S01　持续收包时仍按时重传和维护中继

**P0**　｜　[复现](verification.md#observed)　｜　传输与中继　｜　AI 可离线　｜　前置 无

**触发与影响**　维护依赖本次接收等待空闲 80 ms 或 TCP 关闭，Fed 也未独立驱动。丢弃唯一可靠包，再每 10 ms 送入 Ping，约半秒未见重发，停止入流后才收到。续租延迟是同路径风险，尚未实测。

**建议改法**　给每个会话唯一的维护时钟，按绝对截止时间触发，覆盖 Fed、UDP 和 TCP，不依赖接收循环空闲。续租间隔参考票据期限。与 F01 共用接收接口，避免并发重发和退出后残留任务。

**验收条件**　模拟持续 10 ms 入流，丢弃首个可靠包且无下一条可靠命令。建议在两个初始重传周期内可见补发，应用仅收一次。模拟越过票据期再断开直连，能切回中继。断开后维护任务归零。

**代码定位**　[`punch_transport.rs:158-161`](../../crates/net-p2p/src/punch_transport.rs#L158-L161) · [`punch_transport.rs:1318-1327`](../../crates/net-p2p/src/punch_transport.rs#L1318-L1327) · [`punch_transport.rs:1605-1644`](../../crates/net-p2p/src/punch_transport.rs#L1605-L1644) · [`punch_transport.rs:1752-1815`](../../crates/net-p2p/src/punch_transport.rs#L1752-L1815) · [`session.rs:693-707`](../../crates/desktop-client/src/host/session.rs#L693-L707)

<a id="s02"></a>

### S02　修复 Dual-NV12 双流重组误淘汰

**P0**　｜　[复现](verification.md#observed)　｜　视频重组与传输　｜　AI 可离线　｜　前置 无

**触发与影响**　每轨 48 槽按轨道、子流、帧号排序，满时删最小键。先交主流部分分片再交完整辅流可能挤掉刚写入的主流。预热 60 帧后，即使全部分片齐全也只交付 60/61 帧。

**建议改法**　按完成状态和到达时间淘汰，或拆分子流预算。已完成内容只留去重信息。超时清理独立于是否发过参考帧失效反馈，限制待配对帧和字节总量。

**验收条件**　按验证附录对比 0% 和 20% 纠错，两组交错输入都应交付 61/61。校验双流字节、帧号、PTS，重复包只交一次。反向交错、连续缺片和多轨长跑后内存有界。

**代码定位**　[`video_pipeline.rs:240-248`](../../crates/client-core/src/video_pipeline.rs#L240-L248) · [`video_pipeline.rs:574-580`](../../crates/client-core/src/video_pipeline.rs#L574-L580) · [`video_pipeline.rs:717-720`](../../crates/client-core/src/video_pipeline.rs#L717-L720) · [`video_pipeline.rs:755-785`](../../crates/client-core/src/video_pipeline.rs#L755-L785) · [`fec.rs:553-559`](../../crates/net-p2p/src/fec.rs#L553-L559) · [`fec.rs:594-609`](../../crates/net-p2p/src/fec.rs#L594-L609) · [`fec.rs:641-654`](../../crates/net-p2p/src/fec.rs#L641-L654)

<a id="s03"></a>

### S03　降低视频纠错分片占用的媒体线程时间

**P1**　｜　[实测](verification.md#bench)　｜　Rust 性能与纠错　｜　AI 可离线，固定机器复测　｜　前置 [S02](#s02)

**触发与影响**　桌面固定 20% 纠错，同一媒体线程逐帧分片。当前每片创建并复制填充缓冲，逐字节生成校验。256 KiB 合成帧三轮打包 p95 的中位数 为 1.952 ms，不含编码和网络。

**建议改法**　先固定附录基准和字节一致性测试。复用填充缓冲与系数，减少复制，再评估分块并行或将纠错移出采集线程。保持相同冗余率、分片布局和接收兼容性。

**验收条件**　同机同负载各三轮，提交 64/256 KiB 打包与重组 p50、p95、分配量。建议 256 KiB、20% 打包 p95 相对同轮基线降至少 20%，无损坏、单片丢失仍可恢复。

**代码定位**　[`mod.rs:68-80`](../../crates/desktop-client/src/host/mod.rs#L68-L80) · [`session.rs:1526-1541`](../../crates/desktop-client/src/host/session.rs#L1526-L1541) · [`fec.rs:232-255`](../../crates/net-p2p/src/fec.rs#L232-L255) · [`fec.rs:284-293`](../../crates/net-p2p/src/fec.rs#L284-L293)

<a id="s04"></a>

### S04　给多屏媒体队列设上限并隔离慢屏

**P1**　｜　静态　｜　宿主调度与客户端解码　｜　AI 压测，Windows 双屏复核　｜　前置 [E08](#e08)

**触发与影响**　桌面视频与部分控制队列无界。发送选中整批分片后，中途让出线程仍不重新选择音频和控制。按屏串行采集，共用失败计数。慢屏或慢解码端可能累积旧帧。

**建议改法**　按轨跟踪时限和失败率，视频队列同时限制帧数、字节和帧龄。分小批发包后重查音频与输入。按参考关系跳到可解码帧，保留按键释放等可靠事件。

**验收条件**　模拟 60+144 Hz、一路编码超时、消费端限速 10 分钟。队列高水位不超配置，故障轨单独报告。与不注入故障的相同负载对照，健康轨仍更新，建议其呈现 p95 间隔较同载基线恶化不超过 20%，输入无漏发。

**代码定位**　[`session.rs:561-567`](../../crates/desktop-client/src/host/session.rs#L561-L567) · [`session.rs:607-654`](../../crates/desktop-client/src/host/session.rs#L607-L654) · [`session.rs:1506-1574`](../../crates/desktop-client/src/host/session.rs#L1506-L1574) · [`viewer.rs:217-235`](../../crates/desktop-client/src/viewer.rs#L217-L235) · [`viewer.rs:352-360`](../../crates/desktop-client/src/viewer.rs#L352-L360) · [`session_runner.rs:2272-2276`](../../crates/host-win/src/session_runner.rs#L2272-L2276)

<a id="s05"></a>

### S05　先消除同显卡卫星窗的逐帧回读

**P2**　｜　静态　｜　Windows 图形与解码　｜　D3D11 真机与 GPU 跟踪　｜　前置 [E08](#e08)

**触发与影响**　Windows 部分 MF 解码路径在 GPU 转色后复制到 staging 并 Map 成 CPU 像素，界面再上传。4K RGBA8 每次全帧为 33,177,600 字节，此处是尺寸估算。

**建议改法**　先让同适配器卫星窗直接消费 GPU 纹理，显式管理设备同步和帧生命周期。主窗不可见时跳过重复上传。保留跨适配器、截图和设备丢失回退。

**验收条件**　同一台机器对比 1080p60 与 4K60。正常卫星窗路径逐帧 CPU 回读为 0，记录 CPU、显存、GPU 等待和呈现 p95。颜色对照不退化，设备重置后能恢复。

**代码定位**　[`mf.rs:1199-1206`](../../crates/desktop-client/src/decode/mf.rs#L1199-L1206) · [`d3d11_csc.rs:868-919`](../../crates/desktop-client/src/decode/d3d11_csc.rs#L868-L919) · [`ui.rs:1669-1697`](../../crates/desktop-client/src/ui.rs#L1669-L1697) · [`satellite_win.rs:601-609`](../../crates/desktop-client/src/satellite_win.rs#L601-L609) · [`satellite_win.rs:1080-1096`](../../crates/desktop-client/src/satellite_win.rs#L1080-L1096)

<a id="s06"></a>

### S06　让自适应画质跟随真实链路变化

**P2**　｜　静态　｜　码率控制与传输　｜　AI 模拟，双机弱网复核　｜　前置 [E08](#e08) · [S04](#s04) · [E10](#e10)

**触发与影响**　桌面纠错冗余固定，AdaptiveWan 分支设置配置码率。当前路径未见依据队列、丢包和往返时延持续调整的完整逻辑，不能据名称推断能适应突发限速。

**建议改法**　将链路估计与编码参数切换分开。先用回放数据验证降档、恢复和滞回，再限制调整频率，记录触发原因。显式无损模式不得静默降级。

**验收条件**　回放 80→15→80 Mbps，叠加 0/1/3% 丢包。比较固定档与自适应档的发送速率、队列帧龄、冻结时间和恢复时间。限速时队列不持续增长，回升后无周期性切档。

**代码定位**　[`mod.rs:68-80`](../../crates/desktop-client/src/host/mod.rs#L68-L80) · [`encode_nvenc.rs:486-521`](../../crates/host-win/src/encode_nvenc.rs#L486-L521) · [`encode_nvenc.rs:1289-1296`](../../crates/host-win/src/encode_nvenc.rs#L1289-L1296) · [`encode_nvenc.rs:1939-1945`](../../crates/host-win/src/encode_nvenc.rs#L1939-L1945) · [`session.rs:1526-1541`](../../crates/desktop-client/src/host/session.rs#L1526-L1541)

<a id="s07"></a>

### S07　大剪贴板只补缺片并保护交互延迟

**P2**　｜　静态　｜　可靠传输协议　｜　AI 可离线　｜　前置 [F01](#f01) · [S01](#s01) · [F03](#f03)

**触发与影响**　当前有消息级确认和分批发送，大消息超时重发会重新分片。丢少量分片仍可能重发整条，后续有序操作被延迟。

**建议改法**　先记录重传字节和队列等待，再协商稳定消息标识与缺片位图。控制总在途字节、片数和超时。旧端保留原协议，不破坏粘贴与按键顺序。

**验收条件**　合成 1 MiB 与接近策略上限的数据，分别丢单片、不同轮次不同片、乱序及重复。内容一致且只交付一次，新端单片缺失不再整条重发，提交键鼠排队 p95 和新旧互通结果。

**代码定位**　[`punch_transport.rs:1475-1491`](../../crates/net-p2p/src/punch_transport.rs#L1475-L1491) · [`punch_transport.rs:1541-1570`](../../crates/net-p2p/src/punch_transport.rs#L1541-L1570) · [`punch_transport.rs:2030-2066`](../../crates/net-p2p/src/punch_transport.rs#L2030-L2066) · [`punch_transport.rs:2193-2207`](../../crates/net-p2p/src/punch_transport.rs#L2193-L2207) · [`session.rs:1651-1662`](../../crates/client-core/src/session.rs#L1651-L1662)

<a id="s08"></a>

### S08　中继区分已转发和拥塞丢弃

**P1**　｜　静态　｜　serverd 中继　｜　AI 可离线　｜　前置 无

**触发与影响**　TCP 出站队列满或关闭时 try_send 失败，代码继续增加会话与全局转发包数、字节数。排查卡顿时会高估成功量。

**建议改法**　分别统计尝试、成功入队、实际写出、队列满和通道关闭。明确指标统计位置，保留非阻塞转发，避免慢连接拖累共享 UDP 循环。

**验收条件**　用容量为 1 的假队列覆盖正常、满、关闭和写出失败。尝试数等于成功入队加各类入队失败，字节同样守恒。清理会话后累计值不倒退，旁路正常会话仍可转发。

**代码定位**　[`relay.rs:445-455`](../../crates/serverd/src/relay.rs#L445-L455) · [`relay.rs:617-639`](../../crates/serverd/src/relay.rs#L617-L639)

## 效果 · 10 项

以操作者看见、听见和控制到的实际结果验收。

[E01](#e01) · [E02](#e02) · [E03](#e03) · [E04](#e04) · [E05](#e05) · [E06](#e06) · [E07](#e07) · [E08](#e08) · [E09](#e09) · [E10](#e10)

<a id="e01"></a>

### E01　隐私模式只显示宿主已确认的实际状态

**P0**　｜　静态　｜　Windows 隐私与桌面 UI　｜　AI 模拟，隔离双屏复核　｜　前置 无

**触发与影响**　界面点击即置 ON。任一幕布存在即可置黑屏标志，桌面 Windows 宿主又由这个布尔值推算全部屏数和键鼠锁定。部分成功时可能误导操作者。

**建议改法**　复用真实幕布数量与钩子状态，按物理屏覆盖、键鼠、扬声器分别报告。显示待确认、部分生效、已生效、失败。超时或旧端信息不足显示未确认，允许撤销。

**验收条件**　模拟双屏仅一屏成功、钩子失败、只静音、回执迟到和断连，均不误报完全生效。隔离双机复核本地遮蔽、远端仍有画面、紧急退出与断连恢复。

**代码定位**　[`ui.rs:948-962`](../../crates/desktop-client/src/ui.rs#L948-L962) · [`ui.rs:2844-2867`](../../crates/desktop-client/src/ui.rs#L2844-L2867) · [`virtual_display.rs:616-630`](../../crates/host-win/src/virtual_display.rs#L616-L630) · [`win.rs:816-830`](../../crates/desktop-client/src/host/win.rs#L816-L830) · [`privacy_curtain.rs:694-711`](../../crates/host-win/src/privacy_curtain.rs#L694-L711) · [`session.rs:2025-2039`](../../crates/client-core/src/session.rs#L2025-L2039) · [`session_runner.rs:1491-1500`](../../crates/host-win/src/session_runner.rs#L1491-L1500)

<a id="e02"></a>

### E02　画质标签和协议报告反映实际编码档位

**P1**　｜　[复现](verification.md#observed)　｜　视频协商与桌面 UI　｜　AI 可离线，显卡复核码流　｜　前置 无

**触发与影响**　请求真无损且模拟客户端不支持原生 HEVC 4:4:4 时，Dual-NV12 和 4:2:0 均保留 HardwareLossless 字段，但没有固定 QP，调优为低延迟。GDI 配置也沿用请求值。

**建议改法**　分别记录用户请求、实际编码与降级原因。严格无损无法满足时明确失败或让用户选择回退。连接后显示实际编码、色度与档位，区分编码无损和 RGB 往返误差。

**验收条件**　复核附录三种能力及 GDI 回退。仅实际配置满足无损时显示无损，轨道报告与 UI 一致。真机核对码流，使用 1 像素红蓝字、灰阶和细线图，分别报告 YUV 与 RGB 差异。

**代码定位**　[`ui.rs:2334-2358`](../../crates/desktop-client/src/ui.rs#L2334-L2358) · [`encode_nvenc.rs:383-421`](../../crates/host-win/src/encode_nvenc.rs#L383-L421) · [`encode_nvenc.rs:545-588`](../../crates/host-win/src/encode_nvenc.rs#L545-L588) · [`encode_nvenc.rs:1275-1296`](../../crates/host-win/src/encode_nvenc.rs#L1275-L1296) · [`win.rs:518-528`](../../crates/desktop-client/src/host/win.rs#L518-L528) · [`session.rs:1334-1346`](../../crates/desktop-client/src/host/session.rs#L1334-L1346)

<a id="e03"></a>

### E03　空轮询后仍能恢复关键帧

**P1**　｜　静态　｜　Windows 编码与参考帧恢复　｜　AI 假采集器，NVENC 复核　｜　前置 无

**触发与影响**　DXGI 取帧前就移除关键帧请求，遇到空帧会直接返回。多屏轮询有零等待分支。参考帧失效接口缺失或失败时也可能返回成功，宿主缺少明确的回退信号。

**建议改法**　逐轨保存待恢复状态，确认关键帧输出后再消费请求。让参考帧操作区分已执行和未执行，失败时限频请求关键帧。

**验收条件**　模拟收到请求后连续 3 次空帧、1 次可恢复失败，再给有效帧，首个有效输出须能独立解码。双流同步恢复，另一屏不重建，不持续强刷关键帧。

**代码定位**　[`win.rs:582-608`](../../crates/desktop-client/src/host/win.rs#L582-L608) · [`win.rs:663-698`](../../crates/desktop-client/src/host/win.rs#L663-L698) · [`session.rs:1506-1521`](../../crates/desktop-client/src/host/session.rs#L1506-L1521) · [`encode_nvenc.rs:1957-1999`](../../crates/host-win/src/encode_nvenc.rs#L1957-L1999)

<a id="e04"></a>

### E04　静音重开后继续沿用会话音视频时钟

**P1**　｜　静态　｜　音频与媒体时钟　｜　AI 虚拟时钟，Windows 音频复核　｜　前置 无

**触发与影响**　Windows 桌面宿主重开声音会新建采集器。视频用会话原点，音频只在时间戳为零时补写，采集器自身产生的非零时间戳可能从重开时算起。

**建议改法**　参照独立宿主，在每次新建音频采集器时传入同一会话时钟。清理旧音频缓冲，主屏移除时切换同步参考，记录抛包、欠载与时间戳。

**验收条件**　延迟 60 秒开声、连续静音重开 5 次、切换主屏。音频时间戳不倒退，稳态偏差不随会话时长增大。建议记录稳定 30 秒后绝对音画差 p95，先以 30 ms 为复核目标。

**代码定位**　[`ui.rs:933-944`](../../crates/desktop-client/src/ui.rs#L933-L944) · [`win.rs:870-889`](../../crates/desktop-client/src/host/win.rs#L870-L889) · [`audio_wasapi.rs:673-712`](../../crates/host-win/src/audio_wasapi.rs#L673-L712) · [`session.rs:1404-1406`](../../crates/desktop-client/src/host/session.rs#L1404-L1406) · [`session.rs:1565-1574`](../../crates/desktop-client/src/host/session.rs#L1565-L1574) · [`session_runner.rs:665-671`](../../crates/host-win/src/session_runner.rs#L665-L671) · [`audio_out.rs:95-126`](../../crates/desktop-client/src/audio_out.rs#L95-L126)

<a id="e05"></a>

### E05　光标形状丢失时始终保留可用指针

**P1**　｜　静态　｜　光标通道与桌面渲染　｜　AI 合成光标，双机复核　｜　前置 无

**触发与影响**　发送端逐个淘汰旧形状，接收端满 64 个时整表清空。快通道丢失首次形状或缓存不同步时，主窗没有画出远端光标也可能隐藏本地指针。

**建议改法**　仅远端指针可见且本次实际绘制成功时隐藏本地指针。统一缓存淘汰，缺图时提供限频补发或下次完整形状刷新，尊重远端主动隐藏。

**验收条件**　丢首个形状包、插入 65 种再用第 2 种、跨屏与缩放。远端要求可见时始终有且仅有一个指针，补发后热点正确，远端主动隐藏行为不变。

**代码定位**　[`capture_dxgi_wgc.rs:305-342`](../../crates/host-win/src/capture_dxgi_wgc.rs#L305-L342) · [`punch_transport.rs:1411-1423`](../../crates/net-p2p/src/punch_transport.rs#L1411-L1423) · [`viewer.rs:493-512`](../../crates/desktop-client/src/viewer.rs#L493-L512) · [`ui.rs:3095-3140`](../../crates/desktop-client/src/ui.rs#L3095-L3140) · [`ui.rs:3215-3217`](../../crates/desktop-client/src/ui.rs#L3215-L3217)

<a id="e06"></a>

### E06　数字快捷键与菜单切屏得到同一画面

**P1**　｜　静态　｜　桌面多屏交互　｜　AI 模拟，Windows 双屏复核　｜　前置 [F04](#f04)

**触发与影响**　关闭多屏同显后，初始只订阅主屏。数字快捷键仅改变本地布局和 surface_id，菜单还会发送切流请求。卫星窗另有按序分配逻辑。

**建议改法**　统一菜单、快捷键、热插拔的选屏入口。等待目标轨首帧时标出切换中并暂停错屏输入，超时恢复。卫星窗优先按映射回执绑定本机显示器。

**验收条件**　初始单屏，用菜单和快捷键 2 切到副屏再用 0 恢复屏幕墙，订阅、画面与输入一致。覆盖三远端屏对两本机屏、负坐标和热拔插。

**代码定位**　[`viewer.rs:1036-1057`](../../crates/desktop-client/src/viewer.rs#L1036-L1057) · [`ui.rs:1453-1464`](../../crates/desktop-client/src/ui.rs#L1453-L1464) · [`ui.rs:2825-2834`](../../crates/desktop-client/src/ui.rs#L2825-L2834) · [`ui.rs:3759-3764`](../../crates/desktop-client/src/ui.rs#L3759-L3764) · [`satellite_win.rs:2416-2433`](../../crates/desktop-client/src/satellite_win.rs#L2416-L2433)

<a id="e07"></a>

### E07　断线或迟迟无首帧时提供恢复入口

**P1**　｜　静态　｜　桌面连接体验　｜　AI 模拟，双机断网复核　｜　前置 [F04](#f04) · [S01](#s01)

**触发与影响**　内核已有静默断线检测，桌面移除失败会话后只短暂通知。已认证但没有可显示帧时，等待文案不足以区分网络、采集、解码问题。

**建议改法**　保留失败原因、上次路由和手动重试。区分握手、认证、首帧、已显示和断开。仅对可恢复网络错误限次退避并可取消，主动退出或身份异常不自动重试。

**验收条件**　模拟无首帧、10 秒静默、恢复网络、主动退出、认证失败及取消。建议 5 秒无首帧就给出明确阶段和排查动作，断开后可手动重连，成功仅留一个会话，不重放旧输入和剪贴板。

**代码定位**　[`session.rs:2397-2437`](../../crates/client-core/src/session.rs#L2397-L2437) · [`ui.rs:1725-1744`](../../crates/desktop-client/src/ui.rs#L1725-L1744) · [`ui.rs:1775-1787`](../../crates/desktop-client/src/ui.rs#L1775-L1787) · [`ui.rs:3044-3054`](../../crates/desktop-client/src/ui.rs#L3044-L3054) · [`ui.rs:3143-3152`](../../crates/desktop-client/src/ui.rs#L3143-L3152) · [`viewer.rs:987-1014`](../../crates/desktop-client/src/viewer.rs#L987-L1014)

<a id="e08"></a>

### E08　逐屏区分收帧、解码、上传与实际呈现

**P1**　｜　静态　｜　可观测性与体验测试　｜　AI 模拟，双机测呈现　｜　前置 无

**触发与影响**　现有逐轨 FPS 在送解码前统计，到帧时才更新。每屏帧龄读取会话公共时间。活跃屏能掩盖另一屏停滞，调试信息还会覆盖工作区。四轨单测使用模拟帧。

**建议改法**　逐轨记录到达、解码、上传和可获取的呈现回执。没有呈现时间时明确标为提交。分辨静止源与持续产帧却未显示。全屏默认只留必要提示，详细指标可展开并脱敏导出。

**验收条件**　两轨各收 60 fps，模拟其中一轨仅呈现 30 fps，再暂停该轨 5 秒。读数分开、超时归零、各自帧龄独立。静止画面无误报，默认全屏细字不被诊断条遮住。

**代码定位**　[`viewer.rs:334-360`](../../crates/desktop-client/src/viewer.rs#L334-L360) · [`viewer.rs:1314-1395`](../../crates/desktop-client/src/viewer.rs#L1314-L1395) · [`ui.rs:1673-1698`](../../crates/desktop-client/src/ui.rs#L1673-L1698) · [`ui.rs:3156-3211`](../../crates/desktop-client/src/ui.rs#L3156-L3211) · [`live_control_machine_e2e.rs:392-404`](../../crates/desktop-client/tests/live_control_machine_e2e.rs#L392-L404)

<a id="e09"></a>

### E09　手写笔与多指操作明确原生支持或降级

**P2**　｜　静态　｜　Windows 输入与移动端　｜　AI 事件测试，笔与触控真机　｜　前置 [F09](#f09)

**触发与影响**　协议和 FFI 可传触笔信息，Windows 注入路径把触摸和手写笔合并为鼠标操作，不能凭报文存在就宣称压感、倾角和多指已可用。

**建议改法**　分开协商多触点、压感和倾角支持。保留鼠标兼容模式并明确提示。按触点 ID 维护生命周期，在失焦和断连清理全部接触。

**验收条件**　双指在测试画布上独立移动，笔压三档与倾角能被接收端记录，取消后无残留按下。旧端只展示已支持的鼠标模式。

**代码定位**　[`input_power.rs:901-935`](../../crates/host-win/src/input_power.rs#L901-L935) · [`ffi.rs:998-1042`](../../crates/client-core/src/ffi.rs#L998-L1042) · [`README.md:27-31`](../../README.md#L27-L31)

<a id="e10"></a>

### E10　让仅有 H.264 的客户端也能协商出首帧

**P1**　｜　静态　｜　编解码能力协商　｜　AI 能力矩阵，Windows 干净环境　｜　前置 [E02](#e02)

**触发与影响**　当客户端支持双流着色器但没有原生 4:4:4 时，自适应档可能选择 AV1 或 HEVC 4:2:0。现有条件分支并不覆盖该组合，双流能力无法证明能解这两种单流。未实测黑屏。

**建议改法**　按编码器和色度组合声明实际可解能力。缺信息的旧端选双方已知的兼容档，首帧失败允许一次明确的回退并告知原因，避免循环重建。

**验收条件**　模拟仅 H.264、H.264 双流、HEVC 4:2:0、原生 4:4:4 四组，覆盖三个档位。无 FFmpeg 且无 HEVC/AV1 解码器的客户端应收到可解码 H.264，旧端正常连接。

**代码定位**　[`mf.rs:89-126`](../../crates/desktop-client/src/decode/mf.rs#L89-L126) · [`viewer.rs:869-883`](../../crates/desktop-client/src/viewer.rs#L869-L883) · [`encode_nvenc.rs:486-521`](../../crates/host-win/src/encode_nvenc.rs#L486-L521) · [`win.rs:391-408`](../../crates/desktop-client/src/host/win.rs#L391-L408)
