# Value Lens

Value Lens 是一个面向绘画观察的 Windows 轻量桌面辅助程序：无边框、置顶，用来观察参考图的明度分层与形状概括。它不导出结果、不自动保存工程、不联网，也不注册任何全局热键。

本仓库已补齐 `value_lens_todo.md` 中除人工共存联测以外的剩余工作，并补上了冻结规格中原本没有列进待办的 PDF 路由。当前源码在 v1.5 的基础上完成 **v1.6 三项定点修复**（不改分析算法、缓存、格式路由或其他交互）：(1) 在 exe 中嵌入 `asInvoker` 应用清单，Value Lens 以普通用户权限启动，不再走 UAC 提权/“是否允许此应用对你的设备进行更改”提示；(2) 把用户设计的 V / 透镜图标做成透明多尺寸 `.ico` 嵌入可执行文件资源，并在运行时设置同一窗口/任务栏图标，开始屏幕固定项不再显示默认图标；(3) 窗口最小尺寸由 680×240 降到 180×150 逻辑像素，顶栏在窄窗自动换行，按钮不再限制窗口缩小。v1.5 的功能增量保持不变：移除 SAI 1 (`.sai`) 路由，新增 PaintTool SAI 2 (`.sai2`) 的合并画布预览；PSD/PSB 优先解码完整合并合成图（RLE/原始像素、8/16/32 位），内嵌缩略图只作兜底；顶栏/画布支持移动窗口；Value Lens 聚焦且无控件占用键盘时，左右方向键切换上一张/下一张。最终 v1.6 默认测试 **134 项**、关闭项目预览路由 **119 项**，均 0 failed；13 个真实 PSB 全部解码为完整合并画布，2 个真实 SAI2 夹具与 libsai 期望像素 SHA-256 逐字节一致。**五槽位连续拖拽的屏幕 FPS/峰值内存、Windows 10/11 真实绘画宿主/手写笔/双屏人工联测仍未完成**；逐项证据与限制见 [VALIDATION.md](VALIDATION.md) §10–§13。

## 支持格式

| 格式 | 处理方式 | 失败/缺失兜底 |
| :--- | :--- | :--- |
| PNG、JPG/JPEG | 直接解码到 RGBA | 顶部非阻塞横幅 `Error` |
| PDF | `Windows.Data.Pdf` 载入第 1 页；顶栏同一行内的 `PDF ◀` / `PDF ▶` 与页码翻页 | 单页错误/加密/损坏/8 秒超时只显示横幅，不影响切换列表和关闭 |
| SAI 2（`.sai2`） | 优先解码 `intg` 的 DPCM 无损合并画布（最大长边 8192px、最多 3200 万像素，超大画布解码时采样）；缺失/无效时回退 `thum` 的 `jssf` 缩略图（重建标准 JPEG 后解码）；不读图层 | 有效容器但没有可用预览时为 `Export hint`；签名/头/块表损坏为 `Error` |
| PSD | 优先解码合并合成图（Image Data：原始/RLE PackBits，8/16/32 位 RGB、灰度或索引色；最多 8192px/3200 万像素）；图层与蒙版段只按声明长度跳过；合成图不可用时回退 1036（JFIF）或 1033（旧 BGR）缩略图 | 完整合成图与缩略图都不可用时为 `Export hint`；头损坏/版本不符为 `Error` |
| PSB | 与 PSD 相同，但跳过 `Layer and Mask` 段使用 8 字节长度、RLE 行字节数使用 4 字节（PSD 为 4/2 字节）；32 位线性光颜色转为 sRGB 显示，透明通道保持线性 | 缺失/无效为 `Export hint`；头损坏为 `Error` |

SAI 1 (`.sai`/`.aci`) 已在 v1.5 从格式路由、选择器过滤、拖放提示与测试夹具中移除；`.sai` 现在按不支持格式返回非阻塞 `Error`。SAI 2 只支持 `.sai2`。所有不支持/损坏输入都不会打开系统对话框。

## 构建与运行

需要 Windows 10 1809+ / Windows 11 x64 与 Rust stable（MSVC 工具链）。`Cargo.lock` 已生成；Windows WinRT 绑定与它需要的 `syn` 已放在 `vendor/` 中，构建不需要下载 Windows 绑定源码。

```powershell
cd value-lens
cargo build --release --locked --offline
.\target\release\value-lens.exe
```

`build.rs` 只用标准库生成一个带 `.rsrc` 的 COFF 对象并交给 `rust-lld`，**不需要 `rc.exe`、windres 或额外 crate**。它从 `assets/value-lens-{16,20,24,32,40,48,64,128,256}.png` 组装 `RT_ICON` / `RT_GROUP_ICON`，并嵌入 `assets/value-lens.exe.manifest`（`asInvoker`、PerMonitorV2、Windows 10/11）及版本信息（FileDescription / ProductName 为 `Value Lens`，版本 `1.6.0.0`）。图标透明背景由 `tools/build_icon_assets.py` 从原始设计图导出；可执行文件中的图标可在资源管理器/开始屏幕/任务栏显示，运行时窗口图标由同一份 256px 素材解码。

也可以附带一个或多个文件启动，等价于把它们拖入窗口：

```powershell
.\target\release\value-lens.exe .\drawing.png .\reference.pdf
```

运行中的普通导入方式是在窗口客户区拖放文件，或点击顶栏唯一的 **Import** 按钮；原先重复的 `Drop` 按钮已删除，空状态只保留不可点击的拖入提示。点击 Import 后打开 Windows 原生多选文件对话框，取消不会清空或复位当前视图。

### 关闭 SAI2 / PSD / PSB 预览路由

Cargo feature `proprietary-preview` 是真正的编译开关。默认启用；关闭后 SAI2/PSB/PSD 的路由、测试、解析代码、文件选择器过滤和拖放提示会一起移除：

```powershell
cargo run --release --locked --offline --no-default-features
```

`src/io/decode.rs` 中的 `ENABLE_PROPRIETARY_PREVIEW` 是这个 feature 的运行时可读常量，路由（`#[cfg(feature = "proprietary-preview")]`）与 `drop_hint()` 会随它变化。

## 状态模型（Phase 3）

- `CompareSlot { slot_id, doc_idx, levels, abstraction, overlay_mode }`：每个槽位独立维护自己的参数；`slot_id` 是稳定身份并写入 `CacheKey::slot_id`。
- `AppState { compare_mode, slots, focused_slot, active_idx, cache, ... }`：默认单主图（`slots.len() == 1`、`compare_mode == false`）；只有手动调用 `set_compare_mode(true)` 才进入对比模式，`add_compare_slot` 硬上限为 `MAX_COMPARE_SLOTS = 5`，第 6 个返回 `None`。
- `focused_slot` 是 `slots` 的下标，`active_idx` 始终等于聚焦槽位的 `doc_idx`；切换焦点/文档、关闭槽位的方法会同步两者并清理失效缓存。
- 关闭/移除槽位时 `remove_slot` 立即按 `slot_id` 清理该槽位的全部 `CacheKey` 缓存并重算字节账；`AnalysisRuntime::discard_slot` 同时取消该槽位在途任务，迟到的结果也会经 `key_belongs_to_live_slot` 校验后丢弃。关闭对比模式只保留聚焦槽位并回收其余槽位缓存；`clear_memory`/窗口退出释放全部图像、槽位、缓存和计时。
- 解码路由集中在 `io::decode`：`open_document` 对 PDF 默认载入第 1 页，`open_pdf_page` 配合 `PdfPageRef::previous/next` 翻页，单页失败只返回该页的 `DecodeOutcome::Error`；PNG/JPG 直读并保留全部 Alpha；SAI2 取 `intg` 合并画布或 `thum` 缩略图，PSD/PSB 优先取完整合并合成图再回退缩略图；不可用时为 `DecodeOutcome::NeedsExportHint`。
- 路径读取全程不经过 UTF-8 转换：`path_to_wide` 生成 UTF-16（NUL 结尾），`open_file`/`read_file_bytes` 以 `OsString` 原生表示打开文件，中文、空格、`#`、括号、emoji 等文件名可正常读取；`display_name_for_path` 仅用于显示且保留中文。

## 操作

- **左键或中键拖动图像**：只移动该槽位内部的图像平移；双击图像：复位为适配当前槽位。
- **滚轮 / 双指捏合**：只调整指针所在槽位的图像缩放（以指针为锚点），不改变外层窗口大小。
- **拖动窗口外边缘或四角**：通过原生 `BeginResize` 调整容器/窗口大小，不修改图像缩放和平移。两种手势状态完全独立。
- **移动整个界面**：拖动顶栏的 `≡ Value Lens` 标题（空白顶栏区域也可拖动），或**按住 Alt 后在画布任意位置左键拖动**；两者都发送原生 `ViewportCommand::StartDrag`，移动整个无边框窗口，不修改图像平移/缩放。空状态画布和标题悬停提示都写明该操作。
- **鼠标右键画布**：先聚焦所在槽位，再打开浮动参数面板。面板同时提供色阶（`2..=15`）与概括度（`0.0..=1.0`）的**拖动条 + 数值输入框**；Mask strength（`0.0..=1.0`，全局遮罩不透明度）也用同一套数值输入/滑块规则，在 `In place` 时输入框和滑杆禁用。三个数值框宽度相同（`PARAM_FIELD_WIDTH = 56`）、等宽字体、右对齐到同一列，三条滑杆铺满面板内宽且不再内嵌显示数字。输入在回车或失焦时提交，有限越界值钳位，空/非法输入保留原值；每条滑杆只影响当前聚焦槽位。
- **顶栏（正常宽度单行，窄窗自动换行）**：窗口宽度 ≥ 680 逻辑像素时保持原来的单行居中布局：`≡ Value Lens` 标题（拖动移动窗口）→ `◀` / `▶` 与 `当前 / 总数` → `Compare`（开启后显示 `Compare ON`）→ 开启且未满 5 槽位时的 `+ Slot` → `Import` → 多页 PDF 时的 `PDF ◀ 页码 PDF ▶` → 文件名（占用剩余宽度，按实测宽度省略号截断，悬停看全名）→ `Close`。原重复的 `Min` 与 `Drop` 按钮已删除。窗口更窄时，第一行始终保留拖动把手（宽度不足 260 时显示 `≡`）与右侧 `Close`，其余按钮在同一顶栏内自动折行排列；面板宽度始终跟随窗口（窗口宽度 − 24，上限 720），文件名在宽度 < 300 时不再单独占一行。顶栏实际测量高度仍用于画布上边距，因此按钮不会盖住图像。
- **对比模式**：默认单主图；手动开启后所有槽位以响应式并列网格显示（最多 5 个，宽窗为 3 列，窄窗回退 2 列），点击某格或右键某格会切换 `focused_slot`，各格独立保存 levels、abstraction、overlay 模式；每格标题栏的 `×` 只关闭该槽位并立即回收其缓存/纹理。
- **窗口最小尺寸**：`180×150` 逻辑像素（v1.5 为 680×240）。最小尺寸不再由顶栏按钮总宽决定；即使处于最长顶栏状态（`Compare ON` + `+ Slot` + 多页 PDF 翻页），180 宽窗口的实测顶栏也完全位于窗口内并在 150 高时仍留下画布区域。
- **提示**：损坏、缺预览等结果只在顶部显示可关闭的横幅（Error / Export hint）；不弹系统模态对话框。
- **字体**：顶栏与每格文件名先按实测宽度在 Unicode 边界截断并加单个 `…`，悬停顶栏文件名可看全名；启动时从 Windows 系统字体目录装入 CJK 回退字体，不打包字体、不联网。
- **切换图片快捷键**：Value Lens 窗口聚焦且没有文本框/滑块等控件占用键盘焦点时，按 **←** 切到上一张已导入图片、按 **→** 切到下一张；到达首/尾即停止，行为与顶栏 `◀` / `▶` 一致。文本框聚焦时左右键仍只移动光标、滑块聚焦时仍只调滑块；这是窗口内快捷键，不是全局热键。
- **快捷键与笔隔离**：应用除上述仅在自身聚焦且无控件焦点时响应的 ←/→ 外，从不消费 `Ctrl+Z` / 重做快捷键；不调用 `RegisterHotKey`，不安装低级键盘钩子。只有 Value Lens 聚焦时、且未处于手写笔/触摸 `Event::Touch`（含悬停/移动/橡皮擦取消）接触或其后 0.25 秒抑制窗时，鼠标右键才能打开参数面板。
- **最小化/隐藏/关闭**：最小化或隐藏时取消在途分析并丢弃遮罩 GPU 纹理，停止定时重绘；恢复后从缓存/分析池重新加载。`Close` 与 `on_exit` 释放全部图像、分析缓冲、缓存、纹理、草稿和提示。

## 实现要点

- 统一分析缓冲：`downsample_max_edge` 把最长边限制在 `768..=1280`（默认 `1024`），明度量化与形状概括都在这一个缓冲上计算，再按当前视口矩形映射回屏幕。
- 极性固定：`2` 级为纯黑白；概括度越高，核半径和小区域合并阈值越大，结果色块越大越少。
- 显示防条纹：原图与遮罩纹理都使用 glow 三线性 mipmap 采样，避免大 PNG 非整数倍缩小时出现水平/垂直摩尔纹。
- 形状概括：在常规极性下用形态学众数滤波平滑大色块，再合并“面积过小”或“包围盒窄边过细”的连通域。合并后使用**存活根区域的标签**而不是扫描到的第一个像素标签，避免被吸收的细条纹反向污染整块大区域。真实分析缓冲（短边 ≥512px）在低概括度保留适度平滑下限，减少附着在大区域上的细长毛刺。
- 缓存键是完整 `CacheKey(slot_id, source_id, page, max_edge, levels, abstraction_bucket)`；PDF 页码既写入 `page` 也折进 `source_id`。任一字段变化都不会命中旧遮罩，两个槽位即使显示同一文档、同一参数也不会串用遮罩。
- 缓存有界：最多 6 个遮罩且总量最多 32 MiB，插入时淘汰最老项，但保护当前显示键。
- 后台分析：同一时间只跑一个任务，拖动滑块时最多排队一个最新请求；量化与简化都检查 `AtomicBool` 取消标记。结果只在其完整键仍命中时显示。
- 生命周期：最小化/隐藏时取消分析、丢遮罩纹理并停止重绘；Close 与 `on_exit` 会清除图像、分析缓冲、缓存、纹理、通知和计时。启动后约 1.2 秒空闲时整理一次工作集，分析结束后空闲约 900ms 再整理一次，使空载/单主图空闲工作集保持在 150 MiB 以内（私有提交字节数见 VALIDATION §11.5，不宣称低于 150 MiB）。
- 耗时打点：`PerformanceStats` 保存最近值和 256 个样本的 P95，显示在浮动参数面板底部。
- 分析线程池上限 4 个 worker，避免 rayon 默认按 16 个逻辑核常驻线程。
- 后台调度只覆盖当前布局实际显示的槽位：对比模式按 focused 优先、其余按网格顺序驱动，关闭对比只保留主槽位。结果必须通过完整 `CacheKey` 与活槽位归属校验才能入缓存/显示，旧参数或旧文档的迟到结果不会串用。

## 常用验证命令

```powershell
# 默认 feature（lib 46 + bin 83 + preview 回归 3 = 132）
cargo test --offline

# 关闭 SAI2/PSD/PSB 预览路由（lib 40 + bin 77 = 117）
cargo test --offline --no-default-features

# release 体积
(Get-Item target\release\value-lens.exe).Length

# 1024² 分析缓冲的全流程基准（量化 + 形状简化）
cargo run --release --locked --offline --example benchmark

# 诊断任意文件会得到 READY / EXPORT_HINT / ERROR 中的哪一种
cargo run --release --locked --offline --example check_decode -- .\some.psb

# 导出解码后的紧凑 RGBA 缓冲，供独立工具逐像素交叉校验
cargo run --release --locked --offline --example dump_rgba -- .\some.sai2 .\decoded.rgba
```

## 交付物

- **`dist/ValueLens-v1.6.exe`（最新）**：v1.5 的三项定点修复版（`asInvoker` 清单 / 设计图标 / 180×150 响应式最小尺寸），其余功能与 v1.5 相同。由 `cargo build --release --locked --offline` 产出的单文件 Release 程序，字节数与 SHA-256 见 [VALIDATION.md](VALIDATION.md) §13，与 `target/release/value-lens.exe` 哈希一致。
- `dist/ValueLens-v1.5.exe`：上一版（新增可移动窗口、←/→ 切图、SAI2 合并画布预览、PSD/PSB 完整合成图解码并移除 SAI 1 路由），4,829,696 字节 / 4.61 MiB，保留用于对照；它没有嵌入图标/清单，且最小宽度仍为 680。
- `dist/ValueLens-v1.4.exe`：上一版（Phase 5 UI 调整）Release 程序（4,800,512 字节 / 4.58 MiB），保留用于对照。
- `dist/ValueLens-v1.3.exe`：上一轮（Phase 4 源码）的 Release 程序（4,795,904 字节 / 4.57 MiB），保留用于对照。
- `dist/ValueLens-v1.2.exe`：Phase 3 的上一版 Release 程序（4,718,592 字节 / 4.50 MiB），保留用于对照。
- `dist/ValueLens-v1.1.exe`：上一轮（Phase 3 之前）的交付二进制，保留用于对照。
- `src/`、`examples/`、`tests/`、`vendor/`、`Cargo.toml`、`Cargo.lock`、`build.rs`、`assets/`、`tools/`：可复现源码与构建（`assets/value-lens.ico` 为可直接查看的多尺寸图标，`assets/value-lens-*.png` 为资源与运行时图标来源，`assets/value-lens.exe.manifest` 为应用清单，`tools/build_icon_assets.py` 为从设计原图导出透明图标的脚本）。
- `VALIDATION.md`：自动测试、真实样本、桌面烟雾测试、体积/耗时/内存记录、Phase 4 交互验证和未完成的人工门禁。
- `docs/phase4/`：最终 Release 的五槽位对比网格、参数面板、直输 levels=12 和 Error/Export hint 横幅的桌面烟雾截图（截图底部白条是桌面自动化预览的裁切伪影，不属于应用窗口）。
- `docs/phase5/`：v1.4 的真实样本逐文件结果与哈希、测试摘要、release 基准原始记录、`release-v1.4-memory.txt` 和三张 UI 调整验证截图。
- `docs/phase6/`：v1.5 的默认/预览裁剪测试日志（`test-default.txt`、`test-no-default-features.txt`）、release 构建日志（`release-build.txt`）、release 解码回归（`decoder-regression.txt`）和 SAI2/PSB 独立像素交叉校验（`decoder-crosscheck.txt`）。

## 仍需人工验收

以下项目无法由当前构建环境自动证明，不能标为已通过：

- 与主流绘画软件同屏/双屏、真实手写笔的共存测试（全局快捷键冲突、笔触/中键串扰、跨屏 DPI 换算）。
- 真实硬件上不同 Windows 10/11 显示器缩放组合与长时间运行泄漏观察。
- 8 秒 PDF 超时的真实异常文档覆盖（当前自动化覆盖了合法双页 PDF、损坏路径和缺文件路径，未构造真实加密文档或超时文档）。
- 五槽位连续拖拽的屏幕 FPS（30–60 FPS）与峰值内存：仍未取得真实连续拖拽下的有效实测。独立 release 重算基准的 P95 已在安静窗口通过（五次连续运行 70.37–89.04 ms），但它不含 GPU 纹理上传，也不等同于五槽位同屏拖拽的屏幕帧率；共享桌面仍出现过 250.79 ms 的受干扰结果。
- 空载/单主图常驻工作集：最终 v1.4 已在启动约 1.2 秒空闲整理后复测，空载 **4.54 MiB**、单张 2048×2048 主图 **4.68 MiB**（工作集口径）；对应私有提交为 100.95 MiB / 175.97 MiB，不把工作集数值当作私有内存。单图峰值内存与五槽位峰值内存仍未正式采样。
- v1.5/v1.6 的**真实桌面**交互烟雾（鼠标拖标题/Alt 拖动、按左右键后屏幕内容变化、把 v1.6 实际固定到开始屏幕后目视图标）仍未由自动化完成；窗口移动命令、方向键导航、窄窗顶栏在 180–960 宽范围的布局由 egui 无头 UI 回归覆盖，图标与清单由 PE 资源解析及 Windows FileVersionInfo 验证。v1.5/v1.6 的空载/单图内存也未重新采样，以上 v1.4 内存数值不能冒充 v1.5/v1.6 实测。
- v1.6 的 `asInvoker` 清单已消除程序主动请求管理员权限的路径；若某台机器上仍有 Windows SmartScreen“未知发布者”或第三方安全软件的首次运行询问，那属于代码无法关闭的操作系统/安全软件信誉提示，与本清单所修的 UAC 提权确认不同。

`to do2.md` 的 Phase 1～4 功能项已完成；Phase 5 的门禁结果分三种：测试/真实样本/裁剪评估/Release 构建、体积、空载与单图工作集、独立重算 P95 已通过（共享桌面有干扰波动）；五槽位真实连续拖拽的屏幕 FPS/峰值内存仍未取得有效实测，真实宿主/笔/双屏联测未执行，因此第 5、6 条保持未勾选。不能把功能验证或本机烟雾测试当作人工共存门禁通过。
