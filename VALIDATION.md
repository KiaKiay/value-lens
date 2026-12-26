# Value Lens 验证记录

记录日期：2026-12-24，第二轮交互/形状修复验证补充于 2026-12-25，Phase 4 交互实现与验证见 §9。测量环境：Windows 11（NT 10.0.26300）x64、Intel Core i5-12500H（16 逻辑处理器）、约 16 GB 内存、`rustc 1.100.1` / `cargo 1.100.1`、MSVC 工具链。数值是单机实测，不应理解为所有硬件的保证。

## 1. 自动化测试

| 命令 | 结果 |
| :--- | :--- |
| `cargo test --offline --locked` | 通过：lib 48 + bin 79 + preview 回归 2 = **129 项**（Phase 4 定稿复跑） |
| `cargo test --offline --locked --no-default-features` | 通过：lib 40 + bin 71 = **111 项**（Phase 4 定稿复跑） |
| `cargo build --release --locked --offline` | 通过，产出 `target/release/value-lens.exe`（Phase 4 定稿哈希见 §9） |

测试覆盖：

- sRGB 线性化、Rec.709 感知亮度权重、灰度单调性、`2..=15` 钳位、2 级纯黑白、灰度层数递增。
- 概括常规极性（`0.9` 区域数少于 `0.1`）、匹配调色板/Alpha 保留、极端长宽比容错、取消标记返回 `None` 且不泄露部分遮罩。
- 第二轮修复新增：2px 宽的横/竖细线在低概括度被完整吸收且输出保持大背景色（同时锁死“被吸收区域反客为主污染根标签”的回归）；纹理请求三线性 mipmap；四个缩放握柄位于图像四角。
- `CacheKey` 的四个字段任一变化即失效；缓存数量/字节上限；当前显示键保护；P95 计时；关闭清空全部内存结构。
- PNG/JPEG 解码、损坏 PNG、不支持格式；SAI1/PSB 有/无预览、损坏/截断/错误版本、非法尺寸不 panic。
- 预览回归集：2 个缺预览样本和 7 个损坏/不支持样本全部只得到 `NeedsExportHint` 或 `Error`，没有 panic，非阻塞提示路径 100% 命中、崩溃率 0%。
- Windows.Data.Pdf：以合法两页 PDF 验证第 1/2 页分别渲染、页数汇报和不同长宽比；损坏 PDF 与不存在文件走普通 `Err`。
- Phase 4 新增：levels / abstraction 的直接输入解析、取整、钳位、空值和 NaN 回退；Unicode 文件名按测量宽度截断；1～5 槽位网格非重叠且窄窗可读；五槽位独立调度且焦点格优先；槽位移除/关闭对比后的缓存、视图与纹理回收；切换焦点后右键处理的下一帧重绘由桌面烟雾验证。

## 2. 真实项目样本验证

验证方式：`cargo run --release --locked --offline --example check_decode -- <files...>`。这些外部样本仅下载到 `target/real-corpus/` 做本地验证，**没有打进仓库或发行包**。

### SAI 1（5/5 READY）

来源：[Wunkolo/libsai issue #9 的 sai_tiny_test_files.zip](https://github.com/Wunkolo/libsai/issues/9)；格式参考：[Wunkolo/libsai README](https://github.com/Wunkolo/libsai) 与 [GrazySAI PR #120](https://github.com/grazyping/GrazySAI/pull/120)。

| 文件 | 提取结果 |
| :--- | :--- |
| `sai_rgba_test.sai` | READY 3×3 |
| `sai_test_blending_modes.sai` | READY 3×3 |
| `sai_test_clipping_groups.sai` | READY 3×3 |
| `sai_test_layer_configurations.sai` | READY 3×4 |
| `sai_test_layer_offset.sai` | READY 3×3 |

### PSB（13/13 READY）

来源：[psd-tools tests/psd_files](https://github.com/psd-tools/psd-tools/tree/main/tests/psd_files)，于 2026-12-24 下载。

| 文件 | 提取结果 |
| :--- | :--- |
| `0layers.psb` | READY 160×120 |
| `0layers_tblocks.psb` | READY 150×150 |
| `1layer.psb` | READY 101×55 |
| `16bit5x5.psb` | READY 5×5 |
| `300dpi.psb` | READY 24×36 |
| `32bit.psb` | READY 100×150 |
| `gradient-fill.psb` | READY 100×150 |
| `gray1.psb` | READY 160×107 |
| `masks2.psb` | READY 90×160 |
| `pen-text.psb` | READY 160×160 |
| `text.psb` | READY 160×160 |
| `transparentbg.psb` | READY 100×150 |
| `vector-mask.psb` | READY 100×150 |

结论：真实样本中没有出现需要淘汰该路由的不稳定证据，因此 `proprietary-preview`（原 `aci-psb-preview`，Phase 3 更名为同时覆盖 PSD）默认保持开启。样本都是小型 SAI/PSB 文件，不能替代对超大 PSB 的内存/超时压力验证；Phase 3 新增的 PSD 路由在本轮只有合成容器测试，真实 PSD 样本实测属于 Phase 5。

## 3. Release 体积

`cargo build --release --locked --offline` 产出：

- `target/release/value-lens.exe`：**4,709,888 字节 = 4.49 MiB**，低于 15 MB 下限。
- 第二轮交付副本 `dist/ValueLens-v1.1.exe` 的 SHA-256：`36C31B70AC846DB54DC455709A1072DDC0DEA87D78246ABDBC1C5C50537CA54B`。旧 `dist/ValueLens.exe` 是上一轮二进制，测试时它仍被用户进程占用，未强行覆盖。
- 采用 `lto="thin"`、`codegen-units=1`、`strip="symbols"`、`panic="abort"`。
- 唯一的非 Windows 运行时代码来自静态链接的 Rust 库；PDF 由 Windows 系统自带的 `Windows.Data.Pdf` 提供，没有捆绑 PDF 引擎、WebView2、Electron 或 Python。

## 4. 重算与缓存命中耗时

运行：

```powershell
cargo run --release --locked --offline --example benchmark
```

基准输入为合成的 2048×2048 高细节画面，统一降到 **1024×1024** 分析缓冲；每一轮都执行“感知亮度量化 + 形状概括”，使用与应用相同的 4 线程分析池；矩阵为 levels `{2, 8, 15}` × abstraction `{0.10, 0.35, 0.65, 0.90}`，每组 3 次，共 36 次。

上一轮（相同全流程流量；众数滤波 + 小区域合并）在安静满频状态的稳定结果：

| 项目 | 结果 | 门禁 |
| :--- | :--- | :--- |
| 全流程重算平均 | 56.07 ms | — |
| 全流程重算 P95 | **67.20 ms** | ≤ 100 ms |
| 全流程重算最大 | 69.18 ms | — |
| 缓存命中 P95（10,000 次完整键查找） | **0.0001 ms** | ≤ 16 ms |
| 最长边 2048→1024 降采样 | 12.78 ms | 仅记录 |

补充：上一轮另一次相似运行 P95 为 63.47 ms；在系统有其他负载的一次运行中曾出现 175.57 ms P95 的冷启动/调度离群值，随后重复运行恢复上述范围。

第二轮形状修复后进行了复测，但本轮会话的处理器处于降频状态：Performance Monitor 的 `\Processor Information(_Total)\% Processor Performance` 只有约 **50.2%**，连未改动的 2048→1024 降采样也从约 12.8 ms 升至 34–37 ms。此状态下第二轮 36 次全流程得到 P95 **163–197 ms**（多次运行：163.37 / 164.76 / 180.19 / 185.15 / 197.14 ms，平均约 136–147 ms，最大约 200 ms）；缓存命中 P95 仍为 0.0001–0.0002 ms。按 50% 频率粗略折算约 82–99 ms，但折算不是实测，**因此不能把第二轮代码在满频下的 ≤100 ms 门禁写成已通过，需要安静满频机器复核**。第二轮只在众数积分之外新增了每个连通域一次包围盒统计、细区域判定和根标签选择，均为线性遍历；没有改变众数滤波的复杂度。

缓存命中数字只覆盖 `CacheKey` 查找，不包含首次把 4 MB 遮罩上传为 GPU 纹理；面板同时显示实际首次重算耗时（桌面烟雾测试中约为 84.3 ms）。

## 5. 常驻内存

测量方式：启动最终 release，按 `Get-Process` 的 `WorkingSet64` / `PrivateMemorySize64` 采样。

| 场景 | 工作集 Working Set | 私有提交 Private | 备注 |
| :--- | ---: | ---: | :--- |
| 空载、无图（v1.1，启动后 4 秒） | 89.92 MB | 43.80 MB | 15 个线程；≤150 MB |
| 载入 2048×2048 PNG，分析完成后、空闲整理前（v1.1） | 165.72 MB | 119.64 MB | 暂时高于 150 MB；主要是分析 scratch 已释放但页面仍驻留 |
| 同一进程空闲 900ms 整理后（v1.1） | 4.36 MB | 119.62 MB | 工作集门禁通过；提交量未被伪装成更低 |
| 载入两页 PDF（额外观察） | 整理后 4.6 MB | 191.7 MB | `Windows.Data.Pdf` 初始化带来较高私有提交，不纳入“常规图”门禁 |

实现中的低内存措施：分析池最多 4 线程而不是 16；分析缓存最多 6 项/32 MiB；原位显示时遮罩已生成后释放原图 GPU 纹理；分析结束空闲 900ms 才调用 `SetProcessWorkingSetSize(-1,-1)` 整理工作集，拖动期间不会反复整理。**整理只降低驻留页，不降低提交量**，所以表中同时保留了整理前的 165.72 MB 和私有提交 119.62 MB，便于按不同口径审计。上一轮对应的数值为 155.84 / 109.36 MB，差别来自运行会话的分配与系统缓存状态，未改变上述内存措施。

## 6. 桌面烟雾测试

在真实 Windows 桌面会话对最终 release exe 做了以下操作并观察：

1. 空载启动：窗口标题 `Value Lens`，无边框暗色画布，顶栏显示 `Drop PNG / JPG / PDF / SAI / PSB`、`Min`、`Close`。
2. 以 2048×2048 PNG 启动：图像按视口等比适配；后台分析完成后显示 8 级明度平面化结果；顶栏列出文件。
3. 右键画布：浮动参数面板出现，包含 `Levels (2 = black / white)`、`Abstraction (higher = simpler)`、`In place`、`Mask overlay`、`Mask strength`，底部显示 `Recompute 84.3 ms (P95 84.3 ms) | Cache hit --`。
4. 以合法两页彩色 PDF 启动：顶栏显示 `p.1 / 2`，`Prev` 禁用、`Next` 可用；点击 `Next` 后切换为 `p.2 / 2`，`Prev` 可用、`Next` 禁用，第 2 页以新的长宽比显示。说明默认载入第 1 页与上一页/下一页闭环工作。
5. 点击顶栏 `Close`：随后进程 `HasExited=true`，窗口退出。

第二轮（2026-12-25）对新的 `ValueLens-v1.1.exe` 追加：

6. 顶栏出现可点击的 `Drop / Import`。点击后 `app.getWindows()` 出现标题为 `Import reference into Value Lens` 的原生 Windows 文件对话框；通过文件名输入框选中 2048×2048 PNG 并点“打开”后，对话框关闭、切换列表增加该文件并切为当前图。取消返回空列表时不会复位当前视图（代码路径）。
7. 在 960×720 原生窗口的 1.5× 桌面自动化预览中，左键从 `(730,540)` 拖到 `(660,500)` 后，图像四角握柄精确平移 `(-70,-40)` 个预览像素；此前按 `pointer.delta()` 累加在按下首帧会因旧悬停位置产生大幅跳动，已改为“按下原点 + 绝对位移”修正。
8. 双击画布后图像回到适配窗口的居中位置。
9. 拖动右下角白色握柄后图像由约 1020 预览像素等比缩到约 760，四角握柄仍位于图像四角并保持在中心对称位置；滚轮缩放与重置路径与上一轮相同。
10. 对带 2px 宽细线纹理的 1024×1024 合成图，修复前低概括度输出可见纵向/横向 comb 条纹；修复后 0.1、0.35、0.65、0.9 的遮罩中细线不再残留，0.35/0.65/0.9 的圆、斜带与背景形成连续大色块。原图/遮罩纹理选项的三线性 mipmap 由自动测试锁住，避免大 PNG 在非整数倍缩小时再次产生显示层摩尔纹。

图像加载时还用原生 `PrintWindow` 抓取了 960×720 窗口像素，确认客户区完整填充（桌面自动化工具返回的 1440×1080 截图为缩放/裁切后的预览，其底部白条不属于应用窗口）。

## 7. 未完成的人工门禁

以下项目未执行，不应视为通过：

- Windows 10/11 双屏或同屏下与主流绘画软件的联测：0 例全局快捷键冲突、笔触/中键无串扰、跨屏 DPI 换算正确、关闭后无残留计算/泄漏。
- 真实手写笔（压感、悬停、侧键、橡皮擦）在宿主绘画软件绘图时的共存测试；目前只有 `Touch` 事件路径的自动测试和代码层静态检查。
- 超大真实 PSB/PDF 的内存峰值、8 秒超时实际触发和连续多小时稳定性；当前真实语料都是小型文件，PDF 自动化覆盖正常两页和损坏/缺文件路径。
- Windows 10 老版本（1809/22H2）实机运行；本次只在 Windows 11 build 26300 上运行。

## 8. Phase 3 执行记录（2026-12-25）

执行范围：`to do2.md` 的 Phase 3（状态模型、解码路由与格式降级）全部 8 条。本轮未执行 Phase 4/5 的界面改造、真实样本门禁或性能/内存复核。

| # | 动作 | 改动文件 | 验证 |
| :--- | :--- | :--- | :--- |
| 1 | 定义每槽位独立的 `CompareSlot { slot_id, doc_idx, levels, abstraction, overlay_mode }` | `src/main.rs` | `app_state_exposes_the_slot_model_with_a_fixed_limit_of_five`、`compare_mode_needs_a_manual_switch_and_never_exceeds_five_slots`、`identical_parameters_in_two_slots_still_never_share_a_mask` |
| 2 | 定义 `AppState { compare_mode, slots, focused_slot, active_idx, cache, ... }`，槽位硬上限 5 | `src/main.rs` | 同上；`add_compare_slot` 第 6 次返回 `None`，`MAX_COMPARE_SLOTS == 5` |
| 3 | UTF-8 / 宽字符安全路径读取 | `src/io/decode.rs`、`src/io/pdf.rs`、`src/io/project_preview.rs` | `path_to_wide`/`open_file`/`read_file_bytes`/`display_name_for_path`；测试中文、空格、`#`、括号、`+`、emoji 文件名的解码、路径 UTF-16 往返与缺失文件错误 |
| 4 | PNG/JPG 直读、PNG 透明保留、损坏/不支持非阻塞 `DecodeOutcome::Error` | `src/io/decode.rs` | `png_keeps_zero_semi_and_opaque_alpha_pixels_untouched`（Alpha 0/1/128/255 原样）、`corrupt_png_returns_a_non_blocking_error`、`formats_outside_png_and_jpeg_are_rejected`、`open_document_routes_png_and_prefixes_errors_with_the_display_name` |
| 5 | PDF 默认第 1 页 + 上一页/下一页，单页失败只返回该页 `DecodeOutcome::Error` | `src/io/decode.rs`（`open_document`/`open_pdf_page`）、`src/io/pdf.rs`、`src/app/window.rs` | `the_decode_route_defaults_to_page_one_and_navigates_previous_next_pages`（真实双页 PDF：第 1 页→第 2 页→越界页 Error）、`open_pdf_page_reports_a_missing_pdf_as_a_non_blocking_error_for_that_page`、已有 `an_encrypted_or_damaged_pdf_returns_a_plain_error` |
| 6 | SAI / PSB / PSD 内嵌合成预览提取，缺预览返回 `NeedsExportHint` | `src/io/decode.rs`、`src/io/project_preview.rs`、`src/io/file_dialog.rs`、`src/io/mod.rs`、`tests/preview_regression.rs`、`tests/fixtures/missing_preview.psd` | 新增 PSD 路由（8BPS v1 + 8BIM 1036 JFIF / 1033 旧 BGR）；`psd_extracts_the_embedded_jpeg_and_raw_bgr_thumbnail_without_layers`、`psd_without_a_preview_requests_an_export_and_wrong_versions_are_errors`、`psd_file_route_reads_the_preview_from_a_chinese_named_path`、`damaged_or_truncated_project_files_never_panic`（含 PSD 截断）；预览回归新增缺预览 PSD 与损坏/版本不符 PSD |
| 7 | 独立编译开关 `ENABLE_PROPRIETARY_PREVIEW` | `Cargo.toml`（feature `proprietary-preview`）、`src/io/decode.rs`、`src/io/mod.rs`、`src/io/file_dialog.rs`、`tests/preview_regression.rs` | `cargo test --offline --locked --no-default-features` 通过（lib 40 + bin 60）；关闭后路由、解析模块、文件过滤、`drop_hint()` 与预览回归一起移除 |
| 8 | 槽位关闭/移除或窗口退出时清理 `CacheKey` 与回收内存 | `src/main.rs`（`remove_slot`/`purge_slot_cache`/`discard_slot`/`set_compare_mode(false)`/`clear_memory`/`key_belongs_to_live_slot`）、`src/app/window.rs`（`close_slot`、退出沿用 `release_resources`） | `removing_a_slot_purges_only_its_cache_and_reclaims_bytes`、`turning_compare_mode_off_keeps_only_the_focused_slot_and_its_cache`、`a_late_result_only_belongs_to_a_live_slot_with_the_same_document`、`closing_clears_images_masks_and_timings` |

复跑命令与结果：

```powershell
cargo test --offline --locked
# lib 48 passed + bin 68 passed + preview_regression 2 passed = 118，0 failed

cargo test --offline --locked --no-default-features
# lib 40 passed + bin 60 passed，0 failed
```

说明与遗留：

- PSD 路由本轮仅用合成 8BPS v1 容器验证了 1036/1033 提取、缺预览、版本不符和截断不 panic；真实 PSD 样本与压缩/元数据变体的实测留给 Phase 5 的格式门禁，若届时不稳定可按裁剪条款关闭整个 `proprietary-preview` feature。
- Phase 4 的对比模式网格 UI、双模态控件、去掉 `Drop`/`Min` 按钮等尚未实施；本轮只保证既有右键面板在单槽位下继续工作，并在 `ValueLensApp::close_slot` 提供 Phase 4 UI 可接入的槽位关闭入口。
- Release 构建已复跑：`cargo build --release --locked --offline` 成功，`target/release/value-lens.exe` 为 **4,718,592 字节 = 4.50 MiB**（SHA-256 `8A7F55E5D6E5C690A2EBCC817AB96014F01FFB76C18EF799D6898DEF898209BD`），已复制为 `dist/ValueLens-v1.2.exe`。本轮未重新测量常驻内存、帧率/P95 与真实宿主软件/手写笔/双屏共存，也未做新的桌面烟雾测试；这些仍属于 Phase 5 门禁。

## 9. Phase 4 执行记录（2026-12-25）

执行范围：`to do2.md` 的 Phase 4（窗口交互、双模态调参与界面精简）全部 13 条；Phase 4 的复选框已全部打勾。Phase 5 未执行，真实绘画宿主/手写笔/双屏联测、满频性能与内存门禁复核仍待完成，不能用本节的功能烟雾测试代替。

### 9.1 逐条实现与验证

| # | 动作 | 主要实现位置 | 验证 |
| :--- | :--- | :--- | :--- |
| 1 | 无边框、置顶、DPI v2、非抢占式置顶样式；无全局热键/低级钩子 | `src/app/window.rs`：`enable_per_monitor_dpi_v2`（`main` 在创建 HWND 前调用）、`with_decorations(false)`、`.with_always_on_top()`、`apply_topmost_style`（`WS_EX_TOPMOST` + `SetWindowPos(HWND_TOPMOST, … SWP_NOACTIVATE …)`） | Release 桌面启动观察无系统标题栏/边框；源码与静态搜索无 `RegisterHotKey`、`SetWindowsHookEx` 或低级键盘钩子调用。置顶样式代码为 Windows 分支；未做跨进程 Z-order 时序测量。 |
| 2 | 焦点内手势隔离，笔/触摸不误触右键且不抢宿主快捷键 | `src/app/window.rs`：`GestureGuard`、`secondary_click_allowed`、`clear_widget_keyboard_focus`；无任何 `consume_shortcut` / `consume_key` | `touch_or_pen_contact_and_its_debounce_block_right_click_panel`、`a_pen_hover_move_without_contact_is_still_guarded`、`eraser_cancel_and_unfocused_frames_reset_pen_suppression`；桌面验证窗口失焦时右键不打开面板，聚焦后同一右键才打开并聚焦所在格。真实压感笔硬件仍属于 Phase 5 人工门禁。 |
| 3 | 容器尺寸调整与图像缩放/平移解耦 | `src/app/window.rs`：`window_resize_direction` 仅命中外边缘/四角并通过 `ViewportCommand::BeginResize`；`zoom_view_about` 只改 `ViewState`；`PanGesture` 只由图像内容区的左键/中键启动 | `outer_edges_and_corners_resize_but_the_image_interior_does_not`、`wheel_zoom_changes_only_zoom_and_pan_around_the_anchor`、`fitted_size_preserves_aspect_ratio_and_handles_empty_input`。状态相互独立；本 Phase 4 最终构建的桌面烟雾重点覆盖对比/调参，未逐项手拖原生窗口边框量测。 |
| 4 | 最小化/隐藏休眠计算，关闭释放全部内存 | `src/app/window.rs`：`window_is_inactive`（Win32 `IsIconic`/`IsWindowVisible` + viewport fallback）→ `analysis.pause()` + `textures.drop_masks()`；`release_resources`/`on_exit` 清空缓存、图像、纹理、草稿和提示 | 桌面最小化：进程仍存活、窗口不在屏上，静置 3 秒 CPU 时间仅增约 0.031 秒，工作集约 23.7 MB；随后 `window.show()` 恢复并重新显示遮罩。点击唯一 `Close` 后 `getWindows()` 为空且测试进程退出。相关状态清理测试见 `closing_clears_images_masks_and_timings`。 |
| 5 | 顶栏/网格文件名组件：UTF‑8、字体回退、实测截断省略号 | `src/app/overlay.rs`：`install_font_fallback` 运行时加载系统 CJK 字体；`fit_filename`/`truncate_with_ellipsis` 按 Unicode 边界与实测像素宽度截断；顶栏全名悬停；`src/app/window.rs` 每格标题同样使用 `fit_filename` | `unicode_filename_truncation_uses_char_boundaries_and_one_ellipsis`、`long_cjk_and_emoji_names_fit_measured_width_with_ellipsis`；桌面实际显示 `参考图 ① #全角 (测试)+🎨.png`、中文对比稿名，超长文件名截为 `超长文件名_参考图_练习稿_最终修订…` 且无方块/乱码，证据截图见 §9.4。 |
| 6 | 删除 `Drop` 按钮，仅保留 `Import` 与拖入 | `src/app/overlay.rs`：顶栏只绘制 `Import`；空状态 `paint_empty_hint` 只是不可点击提示文字；拖入路径由 `import_dropped_files` 处理 | `five-slot-grid.png` / `parameter-panel.png` / `non-blocking-banners.png` 顶栏只有单个 Import；静态搜索确认没有旧 Drop 控件。 |
| 7 | 删除重复 `Min`，仅单一关闭入口 | `src/app/overlay.rs` 顶栏只保留 `Close`；`src/app/window.rs` 的 `SwitcherAction::Close` 调 `release_resources` 后 `ViewportCommand::Close` | 各最终截图顶栏只有 Close；桌面点击后窗口关闭、进程退出。 |
| 8 | 上一张/下一张箭头与当前索引、`focused_slot` 联动 | `src/app/overlay.rs`：`SwitcherAction::{FocusedDocument,FocusedSlot,CompareModeChanged}`、`show_item_switcher` 的 `◀`/`▶`；`src/app/window.rs` 的 action 处理；`AppState::focus_document`/`focus_slot` | 桌面五槽位烟雾：`5 / 5` 点时下一箭头 → 顶栏变 `对比稿_B_横幅.png`、计数 `2 / 5`，金色焦点边框仍在第 2 格并显示该格独立的 `8 / 0.35`；把焦点格从 A 切到 B 后其遮罩重新计算约 37.7 ms，没有拿另一格的遮罩复用。 |
| 9 | 手动对比模式开关、最多 5 槽位并列网格、点击切焦点 | `src/app/overlay.rs`：`Compare` / `Compare ON`、`+ Slot`、`compare_grid_layout`/`grid_cell_content`；`src/app/window.rs` 的 `CanvasCell` 逐格绘制、标题与 `×`、点击焦点；`AppState::set_compare_mode/add_compare_slot/focus_slot` | `compare_grid_has_at_most_five_non_overlapping_cells_inside_the_area`、`narrow_compare_grid_still_keeps_every_cell_readable`、`compare_close_buttons_sit_in_the_header_not_in_the_image_area` 及 `src/main.rs` 槽位/调度测试。最终 Release 桌面：默认单图，点 Compare 后显示 `Compare ON`；点 `+ Slot` 四次得到 5 格（3+2），达到上限后按钮消失；五格标题、遮罩和焦点边框正常。点另一格后参数面板显示该格保存值；关掉一格变 2×2 且 `+ Slot` 重现；关闭 Compare 只保留聚焦格。 |
| 10 | levels `2..=15` 双模态：拖动条 + 直接输入；回车/失焦提交、越界钳位 | `src/app/overlay.rs`：`NumberDraft`、`parse_levels_input`、整数 `Slider` + `TextEdit`；滑杆改动覆盖草稿并即时提交，文本只在回车/失焦/切槽位/关面板/失焦窗口时提交 | `levels_input_rounds_clamps_and_rejects_garbage`（下界 `0→2`、上界 `99→15`）。桌面：输入 `12` 回车后数值框=12、滑杆旋钮右移、仅第 1 格遮罩变为 12 级分层且出现新的重算耗时；输入 `99` 回车后显示 `15`（钳位到上界）；未提交的文本不会改动画布。最终截图见 `direct-levels-12.png`。 |
| 11 | abstraction `0.0..=1.0` 双模态：拖动条 + 直接输入；回车/失焦提交、越界钳位 | `src/app/overlay.rs`：`parse_abstraction_input`、`normalize_abstraction`、`format_abstraction`、`abstraction_draft` 与滑杆同步 | `abstraction_input_clamps_and_round_trips_through_canonical_text`（覆盖 0..1000 毫值往返、`1.5→1`、`-0.5→0`、`±inf`、NaN/空/乱码）。Phase 4 迭代构建桌面实测：对聚焦格输入 `0.75` 后、失焦前滑杆/遮罩不变；点击面板其他位置失焦提交后数值框=`0.75`、旋钮移动到约 75%、该格明显更大色块且其他格不变。最终构建保留同一控件代码，其文本提交与滑杆同步由 `direct-levels-12` 实测；abstraction 的最终构建未另行截图，解析/取整由单测覆盖。 |
| 12 | 非阻塞横幅展示 `NeedsExportHint` / `Error`，不弹系统模态框 | `src/app/overlay.rs`：`Notice`/`NoticeKind`、`show_notices`（Foreground Area + Dismiss）；`src/app/window.rs` 导入与 PDF 错误转 Notice | 最终 Release 命令行载入“合法透明 PNG + 损坏 PNG + 无预览 PSD”：合法图正常显示，同时见红色 `Error`（损坏 PNG）与琥珀色 `Export hint`（PSD 转存 PNG/JPG 指引），各有 Dismiss，无系统模态框、无 panic，见 `non-blocking-banners.png`。 |
| 13 | 后台重算与完整缓存键校验，多槽位拖拽不阻塞、不串过期遮罩 | `src/main.rs`：`AnalysisRuntime::drive/poll_finished/discard_slot/spawn`、`visible_target_keys`、`analysis_input_for_key`、`key_belongs_to_live_slot`、`AppState::cache_insert` 保护当前显示键；`src/app/window.rs` 的 `TextureSet` 以完整 `CacheKey` 区分各槽位纹理 | `identical_parameters_in_two_slots_still_never_share_a_mask`、`a_late_result_only_belongs_to_a_live_slot_with_the_same_document`、`a_visible_grid_key_survives_while_older_masks_are_evicted`、`visible_work_targets_follow_the_layout_and_prioritise_the_focused_tile`、`a_cancelled_simplification_returns_none_and_never_a_partial_mask` 等。最终桌面五槽位及逐格调参时界面保持响应、重算结果只更新聚焦格。 |

> 范围说明：上表“桌面”记录是实际 Release 窗口烟雾，不是 Phase 5 的帧率/时延统计。自动化的截图/输入本身会占用 CPU，所以面板显示的 P95 数字（例如最终构建某次五槽位重算 P95 112.3 ms）**不能**用于判定 ≤100 ms 门禁，也不能据此认为门禁失败（需按 Phase 5 在安静环境正式测量）。当前 Phase 5 重算门禁仍未勾选。

### 9.2 本轮定稿时修正的细节

- `src/app/overlay.rs`：对比开关开启文案改为纯 ASCII `Compare ON`（`✓` 在默认字体里显示为缺字方框）；`show_item_switcher` 现在同时返回顶栏实际测量高度；`src/app/window.rs` 用该高度作为画布上边距，窄窗控件换行或 PDF 第三行不会压在网格标题上。
- `src/app/window.rs`：右键处理发生在当帧绘制之后，现显式 `ctx.request_repaint()`，暂停鼠标后也能立即重画新焦点格的边框、顶栏文件名及其已保存参数；关闭某一格后同样请求重绘，使网格重排/槽位计数即时更新。已在最终 Release 中验证“失焦时右键被隔离、聚焦后右键打开并切换到点击格”。
- `src/io/project_preview.rs` 的 Phase 3 测试 `psd_file_route_reads_the_preview_from_a_chinese_named_path` 原先用固定 PID 的系统 `%TEMP%` 目录，受限桌面会话下 `create_dir_all` 返回 `PermissionDenied`（产品功能未失败，纯测试夹具路径问题）。现改为 workspace 内 `target/test-tmp/` 加 PID+纳秒唯一目录，并在创建失败时打印完整路径；单测及两套全量测试复跑通过。这是测试健壮性修正，不改变产品预览解码。
- `README.md`、`to do2.md`、本节验证记录同步更新；Phase 4 桌面截图归档在 `docs/phase4/`。旧版 `dist/ValueLens.exe`、`v1.1`、`v1.2` 未删除/未覆盖，新交付为 `dist/ValueLens-v1.3.exe`。

### 9.3 最终 Release 构建与自动测试

```powershell
# 在 value-lens/ 下，cargo/rustc 1.100.1
cargo test --offline --locked
# lib 48 passed + bin 79 passed + preview_regression 2 passed = 129 passed，0 failed

cargo test --offline --locked --no-default-features
# lib 40 passed + bin 71 passed = 111 passed，0 failed

cargo build --release --locked --offline
# 通过；产出 target/release/value-lens.exe，并复制为 dist/ValueLens-v1.3.exe
```

- 最终 `target/release/value-lens.exe` 与 `dist/ValueLens-v1.3.exe` 均为 **4,795,904 字节 = 4.57 MiB**，SHA-256 均为 `7F21ABB8F4554105DE1C297CF277557F94FACAAB3B8BEACF203E05445912DE57`。体积低于 15 MB 下限；Phase 5 的正式空闲/单图工作集口径仍需按门禁复测（见 §5 旧记录与 §7）。
- `git` 仓库仍未初始化，因此没有 commit diff；最终源码为工作区文件。本轮编辑的产品代码集中在 `src/app/overlay.rs`、`src/app/window.rs` 及上述测试夹具；`src/main.rs`、`src/analysis/*`、`src/io/*` 解码产品代码保持 Phase 3 语义。

### 9.4 最终 Release 桌面烟雾轨迹

证据截图（均为本次 CUA 抓取的 1440×1080 预览，底部白条为预览裁切伪影，真实窗口像素覆盖完整，见 §6）：

- `docs/phase4/parameter-panel.png`：五槽位 + `Compare ON`，右键第 1 格后金色焦点边框移至此格，顶栏文件名切为 `参考图 ① #全角 (测试)+🎨.png`；面板显示 `Levels [8]` 与 `Abstraction [0.35]` 两个直接输入框、各自滑杆及 In place/Mask overlay/Mask strength。
- `docs/phase4/direct-levels-12.png`：在最终 Release 的聚焦格直接输入 `12` 并按 Enter：数值框=12，levels 旋钮同步右移，仅第 1 格画面变得更多灰度层，其他四格仍为各自独立结果。面板底部 `Recompute 80.8 ms (P95 112.3 ms)` 是自动化烟雾读数，非 Phase 5 性能门禁值。
- `docs/phase4/five-slot-grid.png`：最终 Release 默认单主图 → 点 Compare → 点 `+ Slot` 4 次：3+2 五格、无覆盖标题、第 5 格焦点金框、中文/emoji 名可见、超长名省略、达到上限后 `+ Slot` 隐藏；每格标题栏有独立 `×`，顶栏只有 `Compare ON`、`Import`、`Close`。
- `docs/phase4/non-blocking-banners.png`：最终 Release 同一启动中 `透明底_半透明圆与渐变.png` 正常渲染，损坏 PNG 与无预览 PSD 各自生成红 `Error` / 琥珀 `Export hint` 横幅及 Dismiss；无系统模态、无崩溃。透明样本在半透明圆/完全透明区域仍显示正确，无底色合成条纹。

最终无头/桌面测试后确认 `target/release/value-lens.exe` 对应的测试进程已退出；旧版本 `dist/ValueLens.exe`、`ValueLens-v1.1.exe`、`ValueLens-v1.2.exe` 的已运行实例并非本轮启动，按“不关闭用户已有窗口”保留不动。测试用 PNG 与脚本仅放在 `target/phase4-smoke/` 临时验证目录，不进入发行包；发行物是 `dist/ValueLens-v1.3.exe`。

### 9.5 仍未完成（Phase 5）

- 真实 `SAI`、`PSB`、`PSD` 样本在最终二进制的逐一预览稳定性/缺预览提示率复核（当前只有 Phase 3 语料记录与合成/夹具回归；最终 Release 只对缺预览 PSD 做了横幅烟雾）。
- 五槽位连续拖拽帧率/重算 P95/峰值内存、空闲/单图常驻工作集在安静满频环境的正式复测与裁剪拍板。
- Windows 10/11 同屏/双屏与主流绘画软件、真实手写笔（侧键/悬停/橡皮擦）共存实测、0 全局热键冲突、跨屏 DPI 与长时间泄漏。本次仅有代码级隔离、单机 Windows 11 桌面烟雾及逻辑单测，不把上述人工门禁标为通过。

## 10. Phase 5 执行记录（2026-12-25）

执行范围：`to do2.md` 的 Phase 5 共 7 条。**本轮没有改动产品源码**：第 1 条所需打点已经存在，本轮核对并复验其接线；第 2、3、4、7 条取得了相应证据（第 7 条仅体积达标，内存部分未通过/未完成）；第 5、6 条仍未通过或未执行，复选框保持未勾选。不得把本轮记录理解成“Phase 5 全部通过”。

测量环境：Windows 11 build 26300 x64、Intel Core i5-12500H、约 16 GB 内存、单个 1280×720 显示器、`rustc/cargo 1.100.1`。这是有其他应用活动的共享桌面，不是独占的安静性能测试机。原始证据在 [docs/phase5](docs/phase5/)；外部样本只保存在 `target/`，未打进源码或发行包。

### 10.1 内置重算与缓存命中耗时打点（通过）

- `src/main.rs` 的 `PerformanceStats` 已保存最近一次重算/缓存命中毫秒数、各自次数与 256 样本有界队列，并提供最近秩 P95（`recompute_p95_ms` / `cache_hit_p95_ms`）。这早于本轮存在，不是本轮新增的代码。
- 重算接线：`AnalysisRuntime::spawn` 在工作线程起始取 `Instant::now()`，成功发送结果时携带 `started.elapsed()`；`poll_finished` 在取消、活槽位和完整键校验通过后调用 `state.perf.record_recompute(result.elapsed)`（`src/main.rs:893-905`、`870-882`）。
- 缓存接线：`AnalysisRuntime::drive` 仅当完整 `CacheKey` 已在 `state.cache` 中时读取计时 `lookup_start.elapsed()` 并调用 `record_cache_hit`（`src/main.rs:774-785`）；未缓存键走后台任务，不计命中。关闭/清空时同时清零计数与样本。
- 显示接线：浮动参数面板底部显示 `Recompute <last> ms (P95 <p95> ms) | Cache hit <last> ms`（`src/app/overlay.rs:398-413`）；Phase 4 的 [parameter-panel.png](docs/phase4/parameter-panel.png) 与 [direct-levels-12.png](docs/phase4/direct-levels-12.png) 可看到实际读数。
- 本轮 `timing_marks_record_latest_values_and_p95` 通过：100 次重算的最后值、次数、P95，以及缓存命中最后值与次数；`closing_clears_images_masks_and_timings` 通过。示例程序另外用 10,000 次完整键查找记录了缓存命中延迟。

### 10.2 自动测试（通过）

```powershell
# 在 value-lens/ 下，使用用户级 Cargo 配置（rust-lld + xwin 的 MSVC/CRT 库）
cargo test --offline --locked
# lib 48 + bin 79 + preview_regression 2 = 129 passed；doc-test 0；0 failed

cargo test --offline --locked --no-default-features
# lib 40 + bin 71 + preview_regression 0 = 111 passed；doc-test 0；0 failed
```

两套测试退出码均为 0。与本轮门禁直接相关的已通过用例包括：

- 量化极性与 Alpha：`two_levels_are_pure_black_and_white`、`quantization_preserves_every_alpha_byte_without_compositing`、`richer_levels_give_more_gray_steps`、`downsample_keeps_alpha_transparent_and_semi_transparent`、`downsample_does_not_bleed_rgb_from_fully_transparent_pixels`、`fully_transparent_pixels_keep_alpha_zero_and_share_one_hidden_rgb`。
- 概括极性与边界：`higher_abstraction_yields_fewer_regions`、`simplification_only_uses_input_colours_and_preserves_alpha`、`two_level_layers_stay_black_and_white_after_simplification`、`extreme_aspect_ratios_do_not_panic_and_keep_a_valid_buffer`、`thin_vertical_and_horizontal_remnants_are_absorbed_at_low_abstraction`。
- 缓存隔离与生命周期：`cache_key_changes_invalidate_and_equal_keys_are_hash_equal`、`identical_parameters_in_two_slots_still_never_share_a_mask`、`an_uncached_key_is_background_work_not_a_cache_hit`、`a_late_result_only_belongs_to_a_live_slot_with_the_same_document`、`a_visible_grid_key_survives_while_older_masks_are_evicted`、`removing_a_slot_purges_only_its_cache_and_reclaims_bytes`。
- 实测摘要保存在 [test-default.txt](docs/phase5/test-default.txt) 与 [test-no-default-features.txt](docs/phase5/test-no-default-features.txt)。关闭 feature 后 111 项全部通过，说明裁剪路由仍能独立编译和通过其保留测试。

### 10.3 真实 SAI / PSB / PSD 样本（通过；保留预览路由）

方法：`cargo build --release --locked --offline --examples` 后运行 `target/release/examples/check_decode.exe`，每个文件经 `io::decode::decode_file` 一次，按格式分组，逐行核对文件名与数量；某组有 Error 则示例退出非零，本轮三组退出码均为 0。

| 格式 | 样本集合 | 样本数 | READY（有合成预览） | EXPORT_HINT（判定无可用预览） | ERROR | 崩溃 |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: |
| SAI 1 | 已有 `target/real-corpus/`，来自 Wunkolo/libsai issue #9 的 `sai_tiny_test_files.zip` | 5 | 5 | 0 | 0 | 0 |
| PSB | 已有 `target/real-corpus/`，来自 psd-tools `tests/psd_files` | 13 | 13 | 0 | 0 | 0 |
| PSD | `target/phase5-psd-corpus/`，2026-12-25 从 [psd-tools tests/psd_files](https://github.com/psd-tools/psd-tools/tree/main/tests/psd_files) 同名下载，91/91 大小校验通过 | 91 | 83 | 8 | 0 | 0 |
| **合计** | | **109** | **101** | **8** | **0** | **0** |

- 有效预览成功率按全体计 101/109 = 92.7%；按“有预览可提取”的样本计 101/101 = 100%。8 个无可用内嵌缩略图的样本全部返回非阻塞 `DecodeOutcome::NeedsExportHint`（8/8 = 100%），没有走 Error、没有进程退出/panic。全体 109/109 = 100% 未崩溃。
- PSD 的 8 个提示样本：`0layers.psd`、`0layers_tblocks.psd`、`1layer.psd`、`2layers.psd`、`broken-groups.psd`、`cmyk-spot.psd`、`layer_mask_data.psd`、`transparentbg-gimp.psd`。其中 `broken-groups.psd` 的文件名表示其图层结构有测试用途，解码器只读取缩略图资源，该样本没有可用缩略图，故提示转存而非误报 READY。其余 83 个 PSD 均提取到非空预览；13 个 PSB、5 个 SAI 也全部 READY。
- 逐文件名、状态、尺寸、字节数、SHA-256 与来源 URL 见 [real-samples.json](docs/phase5/real-samples.json)。这些是公开测试语料，本轮实测最大文件只有 2,286,497 字节（PSD）/1,149,470 字节（PSB）/106,496 字节（SAI），不能替代对超大真实工程、内存上限和超时攻击的压力测试。
- 非阻塞界面路径：Phase 4 已在最终 v1.3 SHA-256 构建上验证无预览 PSD 出现琥珀色 `Export hint` 横幅、损坏 PNG 出现红色 `Error` 横幅、合法图继续显示且无系统模态框（[non-blocking-banners.png](docs/phase4/non-blocking-banners.png)）。本轮重建的二进制 SHA-256 与 v1.3 完全相同，因此该界面证据适用于同一构建；本轮真实样本验证的是解码结果逐文件分布，不是为 109 个文件逐个截 UI 图。
- **裁剪拍板：不撤掉任何格式，`proprietary-preview` 保持默认开启。** 已测 SAI/PSB/PSD 没有出现“格式可识别但预览提取不稳定到需要整块禁用”的证据，且 PSD 缺预览时正确走引导转存的提示。若未来出现实测不稳定的变体，应按既定红线只通过该 feature 整体裁剪，不改写为依赖重型运行时。

### 10.4 性能：重算 P95 未达标；五槽位 FPS 与峰值内存未取得有效数据

```powershell
cargo build --release --locked --offline --examples
.\target\release\examples\benchmark.exe   # 安静尝试连续运行，另有频率采样运行
```

基准是 `examples/benchmark.rs` 的 release 可执行文件，不是 GUI 拖拽探针：合成 2048×2048 高细节图降到 1024×1024 分析缓冲，矩阵 levels `{2,8,15}` × abstraction `{0.10,0.35,0.65,0.90}`，每组 3 次共 36 次，每次执行“感知亮度量化 + 形状概括”；缓存命中为 10,000 次完整 `CacheKey` 的 `HashMap` 查找。降采样只单独计时，不计入重算；GPU 纹理上传不计入命中。

| 运行 | 平均重算 ms | P95 ms | 最大 ms | 缓存命中 P95 ms | 说明 |
| :--- | ---: | ---: | ---: | ---: | :--- |
| 1 | 140.22 | **165.56** | 166.54 | 0.0002 | 连续安静尝试第 1 次；降采样 39.20 ms |
| 2 | 137.71 | **162.43** | 163.47 | 0.0002 | 连续安静尝试第 2 次；降采样 35.00 ms |
| 4 | 140.70 | **174.78** | 178.42 | 0.0002 | 同进程旁采 CPU 性能计数，见下 |
| 3 | 651.17 | 1945.04 | 2069.37 | 0.0002 | **作废**：无关宿主活动造成明显离群值，仅保留原始记录，不用于门禁判断 |

- **判定：单次重算 P95 ≤100 ms 未通过。** 有效安静尝试两次均为 162–166 ms，采样运行 174.78 ms；缓存命中 P95 稳定在 0.0002 ms，远低于 16 ms 相关目标。缓存命中数字只是完整键查找，不包含 GPU 纹理上传。
- 运行 4 同时采样 `\Processor Information(_Total)\% Processor Performance`，12 个读数约 50–117.6%，中位数 91.6%。频率读数本身随采样窗口波动，且桌面有其他应用负载，故**不能**把本轮称为“安静满频复核通过”；无论频率归因如何，本轮实测数字确实高于 100 ms，门禁状态保持未通过，未通过调参/改源码来伪造结果。
- **五槽位对比 + 连续拖拽的屏幕 FPS（目标 30–60 FPS）与峰值内存：未完成。** 尝试用最终 release 开启交互式性能采样，但共享桌面的外部输入连续移动/缩放窗口、切换焦点，无法稳定完成“导入五张 2048×2048 测试图 → 开启 Compare → 连拖调参”的可信采集；所得交互状态作废，不把静态基准冒充拖拽 FPS。用作输入的合成图脚本与数据仅在 `target/phase5-interactive/`，不进入发行物。Phase 4 的面板 P95 读数同样不是正式性能门禁。
- 因此第 5 条保持未勾选。部分测得的是“独立算力基准 P95 未达标”；FPS 与峰值内存是缺少有效实测，不能写成已测通过或已测失败。

### 10.5 Release 构建、体积与内存（体积通过；内存未全部达标）

```powershell
cargo build --release --locked --offline
# Finished release profile [optimized] target(s)；exit 0
```

- `target/release/value-lens.exe`：**4,795,904 字节 = 4.57 MiB**，低于 15 MB 下限（更低于 25 MB 上限）。
- SHA-256：`7F21ABB8F4554105DE1C297CF277557F94FACAAB3B8BEACF203E05445912DE57`，与 `dist/ValueLens-v1.3.exe` 完全相同。由于 Phase 5 没有改产品源码，本轮没有制造无意义的新版本号或复制同哈希的另一份 exe；v1.3 就是本轮复验的最终 Release 二进制。
- 空载内存：v1.3 启动进入空状态、无导入文档，用 `Get-Process` 读取 `WorkingSet64` / `PrivateMemorySize64` 三次（间隔约 1.2 秒）稳定为 **150.61 MiB 工作集 / 100.77 MiB 私有提交 / 15 线程**；之后一次空闲采样 CPU 总时增长约 0.016 秒，属于常规消息循环。工作集按 MiB 计略高于 150 MB 目标（+0.61 MiB，约 0.4%），**不记为通过**；按十进制 MB 换算 150.61 MiB ≈ 157.9 MB 也同样超目标。该测量是最终 v1.3，非早期 v1.1 的 89.92 MB。
- 单主图（尤其是 2048×2048）载入、分析完成、空闲 900ms 整理后的常驻工作集：本轮未取得有效完整实测。应用只在对文档重算后安排工作集整理，空载启动样本不等价于单图稳定态。因此“空载/单主图工作集 ≤150 MB”不能写为通过，第 7 条保持未勾选。

### 10.6 人工共存门禁（未执行）

当前环境只有一块 1280×720 显示器，没有接入真实压感笔，也没有完成与主流绘画软件的绘图共存联测。因此以下仍全部属于未验证：同屏/双屏跨纹理边界 DPI、与 Photoshop/SAI/CLIP STUDIO 等宿主同时运行时的 0 例全局热键冲突、笔悬停/侧键/橡皮擦与右键面板无串扰、绘图时中键/滚轮不误操作宿主、长时间泄漏。代码级静态检查、`GestureGuard` 单测、Phase 4 的窗口失焦右键隔离烟雾不能代替这些真实硬件/跨进程证据；第 6 条保持未勾选。未安装新绘画软件、未修改系统热键/电源设置或用户文件。

### 10.7 交付状态

| Phase 5 条目 | 状态 | 证据/原因 |
| :--- | :--- | :--- |
| 内置重算/缓存耗时打点 | 完成 | 既有实现已接线；计时单测与面板截图 |
| `cargo test` | 通过 | 默认 129、裁剪 111，均 0 failed |
| 真实 SAI/PSB/PSD 逐文件稳定性与缺预览提示率 | 通过 | 109 样本，101 READY / 8 HINT / 0 ERROR / 0 crash；8/8 HINT |
| 不稳定格式裁剪评估 | 不触发，保持开启 | 无证据要求关闭；关闭 feature 的 111 项测试仍通过 |
| 五槽位拖拽 FPS、重算 P95、峰值内存 | 未通过/未完成 | 独立重算基准 P95 162–175 ms；FPS/峰值内存无有效数据 |
| Windows 10/11 绘画软件、真实笔、双屏共存 | 未执行 | 单屏、无真实笔/宿主联测环境 |
| Release 构建、体积、空载/单图内存 | 部分完成，未勾选 | 4.57 MiB 通过；空载 150.61 MiB 略超；单图内存未完成 |

红线复核：本轮未新增运行时依赖、未联网写入产品逻辑、未新增导出/保存/热键/钩子；仅对既有公开语料做本地验证并写文档。产品仍为无边框置顶、纯透明 Alpha 保留、无导出无留存。验证记录与测试证据只写入仓库文档 `VALIDATION.md`、`README.md`、`to do2.md` 和 `docs/phase5/`。

## 11. Phase 5 复验与主界面/右键面板 UI 调整（2026-12-25 第二轮）

执行范围：按用户要求重新执行 `to do2.md` 的 Phase 5，并完成“主界面 UI 在一条线上、右键面板数字位置对齐”的界面调整。§10 保留为首轮记录；本节是 v1.4 的最终结论。测量环境同 §10：Windows 11 x64、Intel i5-12500H、约 16 GB、单显示器 1920×1080 @150% 缩放、rustc/cargo 1.100.1；仍是共享桌面，不是独占性能机。

### 11.1 UI 调整（已完成）

**主界面顶栏：两行 → 始终一行。**

- `src/app/overlay.rs::show_item_switcher` 删除了原先的标题行 + `horizontal_wrapped` 控件行 + 独立 PDF 页码行，也删除了窄窗回退换行分支；现在只有一条垂直居中的 `ui.horizontal`：`Value Lens` 拖动标题 → `◀` / `▶` 与 `n / total` → `Compare` / `Compare ON` → `+ Slot`（未满 5 槽位时）→ `Import` → 多页 PDF 的 `PDF ◀` + `n/total` + `PDF ▶` → 文件名 → `Close`。名称占用剩余宽度，`Close` 保留 52 px 后再用 `fit_filename` 按实测像素在 Unicode 边界省略号截断；悬停仍看全名。
- `src/app/window.rs` 的 `with_min_inner_size` 从 `[360, 240]` 调整为 `[680, 240]` 逻辑像素，使最长状态（`Compare ON` + `+ Slot` + 多页 PDF 翻页）也在单行内完整显示；`CONTENT_TOP_INSET` 默认值由 86 改为 56，实际仍以每帧测得的 `bar_height` 作为画布上边距。对比网格的响应式布局未改。
- `src/app/overlay.rs` 新增回归单测 `main_toolbar_is_one_measured_row`：在 960×720 的无头 egui 帧中导入一张图并断言测得的顶栏高度 ≤70 px（旧两行布局约 86 px），本次通过。
- 截图证据（均为实际运行窗口）：
  - [ui-release-main-single-row.png](docs/phase5/ui-release-main-single-row.png)：最终 `dist/ValueLens-v1.4.exe`，导入 3 张图（当前为超长 ASCII 文件名），1440×1040 物理像素（960×693 逻辑）：标题、方向箭头、`3 / 3`、`Compare`、`Import`、省略号文件名、`Close` 全在同一行。
  - [ui-compare-panel.png](docs/phase5/ui-compare-panel.png)：五槽位对比 + 右键参数面板，1440×1040 物理像素。此图由 debug 构建的 `VL_UI_SMOKE=compare,fill,panel` 钩子自动进入五槽位并打开面板后抓取（钩子只在 `debug_assertions` 下编译，Release 不含该环境变量逻辑）；版式代码与 Release 相同，debug 下的 `Recompute 300.6 ms` 读数不作为性能证据。
  - [ui-min-width-with-add-slot.png](docs/phase5/ui-min-width-with-add-slot.png)：相同 debug 钩子，在最小窗口宽度 1020×1000 物理像素（680×666.7 逻辑）下验证 `Compare ON` + `+ Slot` 与完整面板仍为单行布局、无控件被挤出。
- 发布后的 `ui-release-main-single-row.png` 由 PowerShell/GDI 抓取实际屏幕窗口；截图前只把测试窗口移动到 (0,0) 并设为 1440×1040 以完整落在 1920×1080 屏幕内，没有修改应用绘制。

**右键参数面板：三个数值框同一右边界。**

- `src/app/overlay.rs` 新增 `PARAM_FIELD_WIDTH = 56.0` 与 `parameter_row(ui, label, hint, control)`：标签/提示靠左，控件用 `Layout::right_to_left(Align::Center)` 锚定到面板右内边缘；三行都走这一条路径，因此标签长度不同不再影响数值框位置。
- Levels、Abstraction、Mask strength 的 `TextEdit` 统一为 `desired_width(PARAM_FIELD_WIDTH)`、`horizontal_align(Align::RIGHT)`、`TextStyle::Monospace`；截图中 `8`、`0.35`、`0.55` 的数字右端与输入框右边界完全重合，三个框等宽且同一列。
- 三条 `Slider` 均 `.show_value(false)` 并移除原 `.text("Value layers")` / `.text("Abstraction (0..=1)")` / `.text("Mask strength")` 尾部标签；进入窗口时设置 `ui.spacing_mut().slider_width = panel_inner - 2`，三条滑杆左右端对齐且铺满面板内宽。数字只出现在对齐后的输入框里，不再出现在滑杆中间（原 `0.55` 的内嵌数字位置与其他两行不一致）。
- Mask strength 复用同一数值草稿机制（新增 `mask_draft`、`settle_hidden_drafts` 在面板/窗口隐藏时提交）：`In place` 时禁用，`Mask overlay` 时可拖滑杆或直接输入；回车/失焦提交，有限越界值钳位到 `0.0..=1.0`，非法/空输入保留原值，仍只影响全局遮罩不透明度，不进入槽位缓存键。Levels/Abstraction 原有提交、钳位、滑杆同步逻辑未变。
- 新增回归单测 `parameter_numeric_fields_share_one_right_aligned_column`：在无头 egui 帧里依次渲染三种标签的数值行，断言三个 `Response.rect` 的 `right()` 与宽度差均 <0.01 px，本次通过。

### 11.2 自动测试（通过）

在最终源码上重新执行并保存完整输出：

```powershell
cargo test --offline --locked
# lib 48 + bin 81 + preview_regression 2 + doc 0 = 131 passed, 0 failed
cargo test --offline --locked --no-default-features
# lib 40 + bin 73 + preview_regression 0 + doc 0 = 113 passed, 0 failed
```

两套退出码均为 0；新增两项 UI 回归测试计入 bin（默认 79→81、裁剪 71→73）。完整摘要见 [test-default.txt](docs/phase5/test-default.txt)、[test-no-default-features.txt](docs/phase5/test-no-default-features.txt)。量化/Alpha、概括极性、缓存隔离、极端长宽比与预览路由裁剪测试全部继续通过。

### 11.3 真实 SAI / PSB / PSD 样本（通过，保持 `proprietary-preview` 开启）

用重新构建的 release `examples/check_decode.exe` 对本地公开语料逐文件复跑（`target/real-corpus` 的 SAI/PSB 与 `target/phase5-psd-corpus` 的 PSD），三组退出码均为 0：

| 格式 | 样本 | READY | EXPORT_HINT | ERROR | 崩溃 |
| :--- | ---: | ---: | ---: | ---: | ---: |
| SAI 1 | 5 | 5 | 0 | 0 | 0 |
| PSB | 13 | 13 | 0 | 0 | 0 |
| PSD | 91 | 83 | 8 | 0 | 0 |
| **合计** | **109** | **101** | **8** | **0** | **0** |

101/101 有可用预览的样本 READY；8/8 缺可用内嵌缩略图的 PSD 返回非阻塞 `NeedsExportHint`；109/109 未崩溃。逐行原始输出见 [real-samples-rerun.txt](docs/phase5/real-samples-rerun.txt)，逐文件哈希/来源仍见 [real-samples.json](docs/phase5/real-samples.json)。结论与 §10.3 一致：没有需要淘汰某格式的不稳定证据，保持默认开启，不执行裁剪。

### 11.4 Release 基准：安静窗口重算 P95 现在达标；仍受共享桌面干扰

`cargo build --release --locked --offline --examples` 后运行 `target/release/examples/benchmark.exe`。该基准仍是 `examples/benchmark.rs` 的 release 独立基准（2048² 合成图 → 1024²，levels `{2,8,15}` × abstraction `{0.10,0.35,0.65,0.90}` × 3 次共 36 次，另测 10,000 次完整 `CacheKey` 查找），不含 GPU 纹理上传，也不是屏幕帧率。

| 运行 | 平均重算 ms | P95 ms | 最大 ms | 缓存命中 P95 ms | 说明 |
| :--- | ---: | ---: | ---: | ---: | :--- |
| 本轮首次 | 160.11 | 250.79 | 331.17 | 0.0001 | 构建/桌面活动干扰下的噪声样本，不作通过依据 |
| 安静复测 1 | 61.75 | **70.37** | 72.05 | 0.0001 | 连续通过 |
| 安静复测 2 | 61.60 | **73.53** | 74.61 | 0.0001 | 连续通过（此两次仅在终端记录，未追加原文件） |
| 安静复测 3 | 64.53 | **84.39** | 84.63 | 0.0001 | 已追加到原始记录 |
| 安静复测 4 | 61.77 | **78.63** | 81.91 | 0.0001 | 已追加到原始记录 |
| 安静复测 5 | 60.47 | **89.04** | 92.53 | 0.0001 | 已追加到原始记录 |

- **单次重算 P95 ≤100 ms：在安静窗口的五次连续复测中通过（70.37–89.04 ms，平均 60.47–64.53 ms）**；缓存命中 P95 0.0001 ms，远低于 16 ms。没有为迎合门禁修改算法或参数。
- **稳定性限定**：同一共享桌面上仍有 250.79 ms 的受干扰运行，且首轮 §10 在更重负载下为 162–175 ms。说明该指标对同时运行的桌面/输入自动化负载敏感，本机没有独占安静性能机的证明；只能记录安静窗口的通过读数，不能保证任何负载下 P95 都 ≤100 ms。
- 原始记录：[benchmark-runs.txt](docs/phase5/benchmark-runs.txt)（含首次噪声运行与本轮三次带时间戳追加）。

### 11.5 Release 构建、体积与工作集（体积/空载/单图通过）

- `cargo build --release --locked --offline`：成功。`target/release/value-lens.exe` 与 `dist/ValueLens-v1.4.exe` 均为 **4,800,512 字节 = 4.58 MiB**，SHA-256 均为 `D803AC06710E49518439F68C5D844AA4D35F96A4C046B52BE1F0031F29180656`；低于 15 MB 下限。
- 本轮为 startup 增加了**一次**空闲工作集整理：`ValueLensApp::new` 把 `trim_working_set_at` 设为约 1.2 秒后，空闲时调用一次已有的 `SetProcessWorkingSetSize(..., -1, -1)`；不改变图像/缓存逻辑，也不在分析进行中或每帧整理。此前只在重算结束后 900 ms 整理一次。
- 最终 v1.4 实测（`Get-Process` 的 `WorkingSet64` / `PrivateMemorySize64`，见 [release-v1.4-memory.txt](docs/phase5/release-v1.4-memory.txt)）：

| 场景 | 工作集（目标 ≤150 MB） | 私有提交 | 线程 | 采样 |
| :--- | ---: | ---: | ---: | :--- |
| 空载启动、空闲整理后 | **4.54 MiB**（通过） | 100.95 MiB | 15 | 3 次间隔 1.2 s 完全一致 |
| 单张 2048×2048 主图、分析完成并空闲整理后 | **4.68 MiB**（通过） | 175.97 MiB | 15 | 4 次间隔 1.2 s 完全一致 |

工作集在空闲时被 Windows 裁到保留区，所以数值很低；**私有提交字节数仍高于 150 MiB（单图 175.97 MiB）**，若按私有内存口径并未达标，本记录不改口径。空载/最小化会按需重新缺页换入，不宣称交互期间工作集始终 4–5 MiB。单图峰值与五槽位峰值内存仍未正式采样。

### 11.6 仍未完成的门禁

- **第 5 条保持未勾选。** 独立基准的 P95 已在安静窗口通过，但“五槽位对比并连续拖拽调参”的真实交互屏幕 FPS（目标 30–60 FPS）与峰值内存没有取得有效实测：本轮桌面输入自动化服务在 UI 截图阶段不可用（多次 `NATIVE_TIMEOUT`），随后仅用应用自身的 debug 烟测钩子与 GDI 抓图验证了静态版式，没有伪造 FPS/峰值数字。UI 改动只涉及顶栏/面板布局，未改分析算法、线程池或缓存路径。
- **第 6 条仍未执行。** 当前环境仍为单显示器、无真实压感笔、未与主流绘画软件同屏/双屏联测；0 例全局热键冲突、笔触/中键无串扰、跨屏 DPI 只能保留为人工门禁。

### 11.7 Phase 5 复验后的交付状态

| Phase 5 条目 | v1.4 状态 | 证据 |
| :--- | :--- | :--- |
| 内置重算/缓存耗时打点 | 完成 | 原接线 + `timing_marks_record_latest_values_and_p95`；面板底部显示；本轮未改算法打点 |
| `cargo test` | 通过 | 默认 131、裁剪 113，均 0 failed（新增两项 UI 回归） |
| 真实 SAI/PSB/PSD 逐文件与缺预览提示率 | 通过 | 109 样本：101 READY / 8 HINT / 0 ERROR / 0 crash；`real-samples-rerun.txt` |
| 不稳定格式裁剪拍板 | 不触发，保持开启 | 三格式均无 Error/崩溃；关闭 feature 113 项通过 |
| 五槽位拖拽 FPS、P95、峰值内存 | **部分通过，仍未勾选** | P95 安静窗口 70.37–89.04 ms 达标（一次干扰运行 250.79 ms）；FPS 与峰值内存仍无有效实测 |
| Windows 10/11 宿主/真实笔/双屏共存 | 未执行 | 单屏、无真实笔/宿主联测环境 |
| Release 构建、体积、空载/单图工作集 | 通过 | v1.4 4.58 MiB；空载 4.54 MiB、单图 4.68 MiB 工作集（私有提交另报 100.95 / 175.97 MiB） |

**UI 调整结论**：主界面顶栏现在始终是单行（Release 截图见 `ui-release-main-single-row.png`）；右键参数面板的 Levels `8`、Abstraction `0.35`、Mask strength `0.55` 三个数值框等宽、等宽字体、右对齐到同一列，三条滑杆左右对齐（`ui-compare-panel.png`、`ui-min-width-with-add-slot.png`），并有两条无头回归测试防止回退。产品仍未新增依赖、导出、保存、网络、全局热键/钩子或系统模态框；`release` 不包含 debug 烟测钩子。最终可交付二进制为 `dist/ValueLens-v1.4.exe`（SHA-256 `D803AC06710E49518439F68C5D844AA4D35F96A4C046B52BE1F0031F29180656`）。

---

## 12. v1.5 增量（用户要求的格式与交互调整）

> 执行时间：2026-12-25。v1.5 不改变分析算法、缓存键、透明通道语义，也没有新增全局热键、导出、保存、联网或第三方运行时。以下记录替代 §10–§11 中关于“SAI / PSB 缩略图路由保持开启”的旧结论；旧记录保留为 v1.4 历史证据。

### 12.1 需求与实现映射

| 用户要求 | v1.5 实现 | 主要代码 |
| :--- | :--- | :--- |
| 可以移动界面的位置 | 顶栏标题改为 `≡ Value Lens` 并保留/强化原生 `ViewportCommand::StartDrag`；空白顶栏区域也是拖动区；新增 **Alt + 在画布任意位置左键拖动** 移动整个无边框窗口。Alt 手势优先于边缘缩放和图像平移，移动不改变图像缩放/平移。空状态与标题悬停均有操作提示。 | `src/app/overlay.rs`、`src/app/window.rs` |
| 用左右键切换多张图片 | 窗口聚焦且无控件占用键盘焦点时，`←` 切上一张、`→` 切下一张（与顶栏 `◀`/`▶` 相同）；首尾停止。文本框/滑块聚焦时让出左右键。仍不注册全局热键。 | `src/app/overlay.rs` 的 `arrow_navigation_target`、`show_item_switcher` |
| 删除 SAI 格式 | 删除 SAI 1 解密、块表、缩略图解析、`.sai`/`.aci` 路由、文件选择器过滤、拖放提示、旧测试夹具与旧测试；`.sai` 现在走 `Unsupported file type` 非阻塞 `Error`。 | `src/io/project_preview.rs`、`src/io/decode.rs`、`src/io/file_dialog.rs`、`tests/preview_regression.rs`、`tests/fixtures/` |
| 增加 SAI2 格式 | 新增 `.sai2` 路由：解析 64 字节头/16 字节块表，优先解码 `intg` 的无损 DPCM 合并画布（最多 8192px 长边、3200 万像素，超限时解码采样），回退 `thum` 的 JSSF（重建基线 JPEG 后解码）。真实夹具验证了 3/4 通道、单瓦片/多瓦片、瓦片列与行结束标记。 | `src/io/project_preview.rs`、`src/io/decode.rs` |
| PSD / PSB 识别不够清晰 | PSD/PSB 不再直接返回 160px 级缩略图：跳过 Layer and Mask 段后优先解码完整合并合成图（Image Data：原始 / RLE PackBits，8/16/32 位，RGB/灰度/索引色；PSB 的 8 字节段长与 4 字节行宽单独处理）；32 位线性光颜色转为 sRGB 显示，Alpha 保持线性。完整合成图缺失/不支持时才回退 1036 JFIF 或 1033 旧 BGR 缩略图。 | `src/io/project_preview.rs` |

对外支持格式变为：**PNG / JPG / PDF / SAI2 / PSB / PSD**。Cargo feature `proprietary-preview` 保留，但现在只控制 SAI2/PSB/PSD 路由。

### 12.2 自动测试

- 最终 `cargo test --offline --locked`：**46 lib + 83 bin + 3 preview 回归 = 132 passed，0 failed**（[test-default.txt](docs/phase6/test-default.txt)）。
- 最终 `cargo test --offline --locked --no-default-features`：**40 lib + 77 bin = 117 passed，0 failed**（[test-no-default-features.txt](docs/phase6/test-no-default-features.txt)）。
- 新增/改写的关键回归：`arrow_key_events_switch_the_focused_document_in_the_toolbar`、`left_and_right_arrows_step_between_images_and_stop_at_the_ends`、`arrows_do_not_navigate_while_a_text_field_owns_the_keyboard`、`dragging_the_title_handle_requests_a_native_window_move`、`psb_prefers_the_full_merged_composite_over_its_small_thumbnail`、`psb_reads_raw_rle_and_sixteen_bit_merged_composites`、`psd_reads_merged_and_legacy_thumbnail_paths_and_the_file_route_is_unicode_safe`、`sai2_decodes_opaque_and_transparent_dpcm_canvases_tile_markers_and_oversize_fallback`、`real_sai2_fixtures_decode_their_lossless_integrated_images`、`missing_preview_sai2_psb_and_psd_always_show_an_export_hint`、`damaged_files_of_every_route_return_errors_and_never_crash`。
- 测试过程说明：在 `cargo fmt` 后第一次全量运行时，两条既有 PDF WinRT 8 秒超时测试因当时桌面负载超时失败（80 passed / 2 failed，失败在未改动的 `src/io/pdf.rs`）；立即单独重跑全量即全部通过，并保存了最终日志。这里如实记录一次瞬态失败，不把它改写为从未发生。

### 12.3 真实项目文件解码回归

最终 Release 的 `examples/check_decode.exe` 对本地语料逐文件复核（[decoder-regression.txt](docs/phase6/decoder-regression.txt)）：

| 组 | 样本 | READY | EXPORT_HINT | Error | 崩溃 |
| :--- | ---: | ---: | ---: | ---: | ---: |
| SAI2（随仓库的两个合成真实容器夹具） | 2 | 2 | 0 | 0 | 0 |
| SAI2 缺预览夹具 | 1 | 0 | 1 | 0 | 0 |
| PSB（`target/real-corpus`，psd-tools 公开测试语料） | 13 | 13 | 0 | 0 | 0 |

**PSB 清晰度提升（同一语料、旧缩略图结果对照）：**

| 样本 | v1.4 返回的缩略图 | v1.5 完整合并合成图 |
| :--- | ---: | ---: |
| `0layers.psb` | 160×120 | **1600×1200** |
| `gray1.psb` | 160×107 | **1800×1200** |
| `masks2.psb` | 90×160 | **640×1136** |
| `pen-text.psb` | 160×160 | **300×300** |
| `text.psb` | 160×160 | **400×400** |
| `300dpi.psb` | 24×36 | **100×150** |
| 其余 7 个本身画布不超过缩略图尺寸的样本 | 原尺寸 | 仍为完整画布原尺寸（5×5、101×55、100×150、150×150） |

**独立像素交叉校验（[decoder-crosscheck.txt](docs/phase6/decoder-crosscheck.txt)）：**

- SAI2：`tests/fixtures/sai2_small_rgba.sai2`（200×150，4 通道、透明）与 `sai2_multi_tile_rgb.sai2`（600×300，3 通道、3×2 瓦片）由 libsai 派生的 `expected-sha256.json` 期望值校验；将本解码器 RGBA 还原为 BGRA 后 SHA-256 分别为 `6006a5b5…f9dc` 与 `114dc97d…efe1`，均 **MATCH**。两个夹具来自 [MakarovMM96/TestProject](https://github.com/MakarovMM96/TestProject) 的 `Sai2Recovery.Tests/Fixtures`，其说明写明由 libsai crosscheck/builder 生成；仅作合成测试数据，不含个人画作。
- PSB：用独立 Python 库 `psd-tools` 的 `topil()` 对 13 个 PSB 完整合成图逐字节比对。5 个 8 位 RGB 样本差异 **0 字节**；16 位样本最大差 1 个 8 位级；32 位线性光样本经本解码器 sRGB 编码后最大差 1–6 个 8 位级；灰度样本存在 0–9 个 8 位级的色彩管理舍入差；`transparentbg.psb` 的半透明边缘因 `psd-tools.topil()` 与直接读取原始直通 RGBA 的呈现方式不同出现最大 125 级差，本解码器保留文件中的 RGB 与线性 Alpha，不用该库的透明合成结果覆盖原始通道。该参考库仅用于本地校验，没有加入产品依赖。

### 12.4 UI 验证与未完成项

- 无头 egui 回归验证了：←/→ 实际切换焦点文档、首尾停止、文本框持有焦点时不切图；在标题上按下并拖动会向 viewport 发出 `ViewportCommand::StartDrag`。
- 桌面控制服务（CUA）在尝试启动本机 Release UI 烟雾时多次请求超时，且未出现可操作窗口；因此**未取得 v1.5 的实际桌面截图，也未用真实鼠标/键盘完成屏幕级拖窗和切图验证**。没有用其他脚本伪造屏幕输入或声称该门禁已通过。
- v1.5 新增了 PSB/SAI2 项目解码路径，未重新做空载/单张常驻内存、五槽位连续拖拽 FPS 或峰值内存采样；§11.5 的 v1.4 内存数字只属于 v1.4。大尺寸 PSB/SAI2 的峰值内存与加载时延没有实测，只通过代码上限（8192px 长边、3200 万像素输出、单行/单瓦片缓冲与 tile 大小上限）约束最坏分配。
- 既有真实绘画宿主、真实压感笔、同屏/双屏 DPI 人工共存门禁仍未完成，状态不变。

### 12.5 最终交付二进制

- `dist/ValueLens-v1.5.exe`：**4,829,696 字节 = 4.61 MiB**，SHA-256 `C9F7B68E9AA8112B3C5D8DF2D65828C67B77F19D68A61AC2C74CE7519082E46B`；与 `target/release/value-lens.exe` 相同。
- 最终 Release 构建日志：[release-build.txt](docs/phase6/release-build.txt)。构建告警仅来自 vendor 的 `windows-*` 绑定，`value-lens` 自身无编译告警。

---

## 13. v1.6 定点修复（启动权限确认 / 开始屏幕图标 / 最小窗口尺寸）

> 执行时间：2026-12-26。v1.6 **只**修改用户点名的三项：每次启动弹出“是否允许”、固定到开始屏幕后没有设计图标、主界面无法缩到更小（被顶栏按钮限制）。没有改动分析算法、缓存键、透明通道语义、格式路由、拖放、快捷键、参数面板或其他交互；没有新增网络、导出、留存或第三方运行时。

### 13.1 用户要求与实现

| 用户报告 | v1.6 实现 | 主要文件 |
| :--- | :--- | :--- |
| 1.5 每次总是弹出“是否允许” | v1.5 的 PE **完全没有资源目录**（无清单）。v1.6 在 `RT_MANIFEST` 中嵌入 `requestedExecutionLevel level="asInvoker" uiAccess="false"`，明确声明普通用户权限、不请求提权；同时声明 Windows 10/11 兼容、PerMonitorV2、longPathAware。`SetProcessDpiAwarenessContext` 仍保留为无害的运行时兜底。 | `build.rs`、`assets/value-lens.exe.manifest` |
| 固定到开始界面后不显示设计的图标 | 以用户提供的设计原图（1024×1024 WebP，深色圆角方砖 + 白色 V / 透镜）为唯一来源，把原图的不透明白色画布分离为真实透明 Alpha、保留抗锯齿圆角并裁到方砖边界（698×698），再由同一母版生成 16/20/24/32/40/48/64/128/256 九档透明 PNG。`build.rs` 把它们写成 `RT_ICON` × 9 与一个 `RT_GROUP_ICON`（132 字节，9 个 GRPICONDIRENTRY），同时写 `RT_VERSION`。运行时 `ViewportBuilder::with_icon` 使用同一 256px 素材，任务栏/Alt+Tab 也不再回退默认图标。 | `assets/value-lens-*.png`、`assets/value-lens.ico`、`tools/build_icon_assets.py`、`build.rs`、`src/app/window.rs` |
| 主界面希望缩得更小，不受上方按钮限制 | 最小内尺寸 `680×240 → 180×150` 逻辑像素。宽度 ≥ 680 时保持原单行顶栏不变；更窄时第一行固定拖动把手 + 右侧 `Close`，导航 / Compare / + Slot / Import / PDF 翻页在顶栏内自动折行，面板宽度 = 窗口宽 − 24（上限 720），顶栏测量高度继续作为画布上边距。极窄时不再为文件名单独留行。 | `src/app/window.rs`（`MIN_WINDOW_WIDTH/HEIGHT`）、`src/app/overlay.rs`（`TOOLBAR_SINGLE_ROW_MIN_WIDTH`、`draw_toolbar_controls`、窄窗分支） |

### 13.2 资源与清单验证（Release）

证据：[resources-v1.6.txt](docs/phase6/resources-v1.6.txt)。

- PE 资源目录 RVA `0x4a7000`、大小 `0x1296c`，根下 4 类：`RT_ICON(3)` 9 个、`RT_GROUP_ICON(14)` 1 个、`RT_VERSION(16)` 1 个、`RT_MANIFEST(24)` 1 个。各 RT_ICON 载荷以 `\x89PNG` 开头，字节数与 `assets/value-lens-*.png` 一致。
- Windows `shell32!ExtractIconExW(path, -1, …)` 返回图标组数 **1**；`ExtractIconExW(path, 0, …)` 同时返回非空的 large HICON 与 small HICON（验证后已用 `DestroyIcon` 释放）。这证明资源树/组图标被 Windows 外壳正确识别，不只是 PNG 文件存在。
- `Get-Item …VersionInfo` 读到 `FileDescription=Value Lens`、`FileVersion=1.6.0.0`、`ProductName=Value Lens`、`ProductVersion=1.6.0.0`、`CompanyName=Value Lens`、`InternalName=ValueLens`、`OriginalFilename=ValueLens.exe`。
- 从 PE 原样提取的清单包含 `level="asInvoker"`、`uiAccess="false"`、`PerMonitorV2`；**不包含** `requireAdministrator` 或 `highestAvailable`。旧 v1.5 的 `.rsrc` 数据目录为 0、无任何清单/图标资源，这是本次修复的直接依据。
- `assets/value-lens-icon-master.png` 与九档 PNG 的圆角外侧像素 Alpha=0；透明像素的 RGB 保持砖体深色，缩小时不会产生白边。`src/app/window.rs` 新增单测 `designed_window_icon_decodes_to_transparent_rgba` 验证 256×256 RGBA、四角透明、中心与白色标记不透明。九档图标在深/浅背景上的实际外观预览：[icon-v1.6-contact-sheet.png](docs/phase6/icon-v1.6-contact-sheet.png)（上排为 16–256 原始大小，下排为小尺寸放大查看）。

### 13.3 窄窗布局回归（egui 无头，最长顶栏状态）

测试 `toolbar_fits_and_leaves_canvas_at_every_supported_window_size` 构造最长状态：`Compare ON`、槽位数 2（因此 `+ Slot` 可见）、当前为 5 页 PDF 的第 2 页（`PDF ◀ 2/5 PDF ▶` 可见）、长中文文件名；对每个窗口尺寸在全新 `egui::Context` 中跑 3 帧取稳态，并读回 `vl-document-switcher` Area 的实际矩形。原始输出：[ui-v1.6-toolbar-measurements.txt](docs/phase6/ui-v1.6-toolbar-measurements.txt)。

| 窗口逻辑尺寸 | 顶栏 Area 矩形（屏幕坐标） | 距顶栏底部到窗口底部 |
| :--- | :--- | ---: |
| 180×150（最小） | `[12,12] – [180,126]` | 24 px（画布上边距 8 px 后仍有 16 px 可见区） |
| 200×150 | `[12,12] – [200,105]` | 45 px |
| 260×150 | `[12,12] – [260,84]` | 66 px |
| 299×150 | `[12,12] – [299,84]` | 66 px |
| 300×150 | `[12,12] – [300,84]` | 66 px |
| 420×170 | `[12,12] – [420,80]` | 90 px |
| 560×220 | `[12,12] – [560,80]` | 140 px |
| 679×240（换行模式） | `[12,12] – [679,80]` | 160 px |
| 680×240（原最小宽度，单行） | `[12,12] – [680,42]` | 198 px |
| 960×720（原默认，单行） | `[12,12] – [744,42]` | 678 px |

断言：每个尺寸顶栏左/上 ≥ 0、右边界 ≤ 窗口宽 + 0.01、底边 ≤ 窗口高 − 16；实测高度与 `bar.response.rect.bottom()` 一致。原 `main_toolbar_is_one_measured_row`（960 宽单行）仍通过。窄窗时按钮使用与单行模式相同的 `draw_toolbar_controls` 控件与动作，未复制出第二套行为。

### 13.4 自动化测试

- 默认 feature：`cargo test --locked --offline` → lib **46** + bin **85** + preview_regression **3** = **134 passed, 0 failed**。日志：[test-v1.6-default.txt](docs/phase6/test-v1.6-default.txt)。
- 关闭 `proprietary-preview`：`cargo test --locked --offline --no-default-features` → lib **40** + bin **79** = **119 passed, 0 failed**。日志：[test-v1.6-no-default-features.txt](docs/phase6/test-v1.6-no-default-features.txt)。
- 相对 v1.5 只新增 2 条回归：`toolbar_fits_and_leaves_canvas_at_every_supported_window_size` 与 `designed_window_icon_decodes_to_transparent_rgba`；其余 132/117 项原测试全部保持通过。

### 13.5 Release 构建、启动烟雾与边界

- `cargo build --release --locked --offline` 成功；完整日志：[release-v1.6-build.txt](docs/phase6/release-v1.6-build.txt)。告警仅来自 vendor 的 `windows-*` 绑定，`value-lens` 自身无编译告警。
- `dist/ValueLens-v1.6.exe` / `target/release/value-lens.exe` / `D:\desktop\value lens\dist\ValueLens-v1.6.exe` 三份哈希一致：**4,946,944 字节 = 4.72 MiB**，SHA-256 `5899C2EB30A625B0A4D1A0D7E11A78F5FBBBD834C4DC576A43BD1068D8C22778`。比 v1.5 的 4,829,696 字节增加 117,248 字节，来自九档图标、版本资源、清单及运行时图标素材。
- Release 启动烟雾（普通 shell 启动工作区副本，等 3 秒后查询进程）：`HasExited=False`、`Responding=True`、`MainWindowTitle=Value Lens`、`MainWindowHandle≠0`、工作集约 4.24 MiB；调用 `CloseMainWindow()` 后正常退出，退出码 0，无遗留进程。未通过该烟雾读取界面像素，也未将其冒充截图/交互验证。
- **未完成/限制**：桌面控制服务（CUA）对 Value Lens 的访问请求超时，未获授权，因此没有对 v1.6 窄窗实际画面、任务栏图标或“固定到开始屏幕”的目视截图；结论分别来自无头 egui 布局测量、PE 资源解析与 Windows `ExtractIconExW`。用户机器上旧的开始屏幕固定项仍指向 `ValueLens-v1.5.exe`（其图标缓存/目标不会自动变成 v1.6），需要取消旧固定项并把 `ValueLens-v1.6.exe` 重新固定；Explorer 若缓存了旧图标，重新固定新版即可。
- `asInvoker` 清单解决的是程序触发 UAC 提权确认的路径（且旧版确实没有清单）。如果实际弹窗来自 Windows SmartScreen 的“未知发布者”或第三方安全软件对未签名新 exe 的信誉提示，那不属于 UAC，本地未签名构建无法通过代码关闭；本次未改动系统安全设置，也未对 exe 做代码签名。
- v1.6 未重新进行 v1.4 的空载/单图内存、五槽位连续拖拽 FPS/峰值内存、真实绘画宿主/压感笔/双屏人工联测；这些门禁状态不变。分析热路径未改动，仅启动时额外解码一张 256×256 图标并在资源中多约 115 KiB 只读数据。
