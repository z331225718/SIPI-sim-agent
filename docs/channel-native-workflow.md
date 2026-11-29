# SIPI 原生 Channel 工作流

2026-09-09。产品代码、入口和示例均位于 SIPI-sim-agent。本轮纠正了此前将新增 channel
CLI/bench 放入外部 PyBERT 仓库、但未连接 SIPI 的交付偏差。

## 入口与代码归属

默认 `sipi channel simulate` 在进程内调用本仓库 `sipi-pybert-direct::run_sim_native_json`，
对应 PB-02 `sim-native` 的现有输入和数值工作流。没有调用 Python、外部 PyBERT checkout、
独立 `sipi-pybert-direct.exe` 或 ADS。ADS 只属于另行运行的对照 bench。

默认兼容模式只增加 CLI 传输、示例和显示/导出；不另写 PRBS、FFT、metallic line、CTLE、FFE 或 DFE/CDR。
`meta.json` 的六键结构和 `arrays.npz` 保留原工作流输出，不注入 SIPI 字段。
兼容 metadata 中保留的 `pybert-python` 等上游标签不代表启动过 Python；
实际执行方及可执行文件 SHA-256 单独记录于 `receipt.json`。
另有显式 `physical-voltage-v1` 模式，增加独立的负载电压和 impulse 时间原点处理；
它不覆盖 PB-02 行为，具体合同见下文。

候选构建：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\tools\build_windows.ps1 -Check -Channel
powershell -NoProfile -ExecutionPolicy Bypass -File .\tools\build_windows.ps1 -Channel
$sipi = '.\target\x86_64-pc-windows-msvc\release\sipi.exe'
& $sipi channel init channel-request.json
& $sipi channel simulate channel-request.json --output-dir results/channel-native-run
Start-Process .\results\channel-native-run\report.html
```

直接使用 Cargo 时：`cargo build --locked --release -p sipi-cli --bin sipi --features pybert-direct-integration`。
`channel help`、`commands --json`、`protocols --json` 提供机器可读发现信息；argv 型路由
（`channel help`/`init`/`simulate`/`sweep`、`ami help`/`run`）接受一个尾部 `--json` 并与不带时同义，
因为输出本来就是 JSON 信封。
所有命令使用现有 `sipi.cli.response.v1` 外层 JSON；错误沿用路径无关的结构化诊断，诊断 `message`
现在携带失败阶段自己的原因（例如 DC/网格/端口映射/stage 文件名），不再统一写成 "command failed"。

`includeJitter`/`includeBathtub` 需要分析窗口内至少两个完整 pattern 周期（PRBS9 → ≥1022 UI）；
512 bit 模板不满足，会以可读原因失败并在 `channel help` 的 `analysis_requirements` 里预先说明。

## 输入与输出

`channel init` 写出嵌入 exe 的 [metallic-line.json](../examples/channel-native/metallic-line.json)，
不是下载外部 fixture。输入采用已有 `pybert.simulation.v1`：

- 示例：32 Gbit/s NRZ、PRBS9 seed 17、512 bit、每 UI 16 点、dt 1.953125 ps。
- 通道：5 cm analytic metallic line，100 ohm 源/负载，显式端接电容；
  125 MHz 步进、64 GHz 最高频率、raised-cosine window、1 ns impulse 请求。
- 所有输入数值均为 SI 单位。频率网格、窗口和 impulse 截取采用现有 PB-02 行为；
  不把 64 GHz 输入带宽冒称为采样网格 256 GHz Nyquist 的实测覆盖。
- 也可使用已有 `impulse_response` 合同；`impulseResponseVoltsPerSecond` 是 V/s，
  core 按 dt 转换为离散卷积系数。不得将已离散化的 V/V kernel 直接填入这个字段。
- TX/RX、噪声和分析配置原样送入现有工作流，不强制关闭用户启用的均衡器。
  不支持的原生分支明确失败，不偷偷切 Python。该入口不额外支持 Touchstone 文件参数，
  也不改变 PB-02 会丢弃 direct-only CTLE impulse 扩展的兼容行为。

| 文件 | 内容 |
| --- | --- |
| `request.json` | 实际读取的原始请求字节 |
| `meta.json` | PB-02 生效输入、metadata、metrics 与 diagnostics |
| `arrays.npz` | 原生输出的完整数组集合 |
| `waveforms.csv` | time_s、TX、post-channel、RX input、RX output，全部原网格样点 |
| `channel-impulse.csv` | 从零开始的离散 kernel 时间轴和 V/V 系数，不再乘 dt |
| `report.html` | 完整波形/impulse 数据、离线曲线、工件链接、生效配置及诊断 |
| `channel-report.js` | 随 exe 内嵌输出的离线浏览控件，不访问网络、不需要 Node |
| `receipt.json` | 成功完成标志；绑定全部上述工件和当前 exe 的长度/哈希 |

CSV 使用可 round-trip 的 f64 十进制，不拟合、不重采样、不调时移、不缩放。
HTML 初始窗口为波形前 32 UI、impulse 前 4096 点，但嵌入的是完整原始波形和 impulse。
可以调整起始样点、窗口点数和游标，跳到最后一个样点；各阶段可分别开关，读数表保留
原始 `time_s` 和 f64 值。每窗最多显示 4096 个连续原始样点，不降采样、插值或峰值对齐。
窗口范围在报告中明示，不能以图片代替全量数值比较。所有原生数组仍在 NPZ 中。
浏览需保持 `channel-report.js` 与 HTML 同目录；禁用脚本时仍有原来的静态首窗和工件链接。
没有本地服务器、远端脚本或浏览器外的运行时依赖；CSP 禁止内联可执行脚本，只允许同源
脚本。实际离线运行不发起网络请求。

请求最多 16 MiB，单份 CSV 和 HTML 各最多 256 MiB；core 仍执行请求中的数值资源限制。
HTML 数值数组按借用切片流式写出，不先复制成一份完整 JSON 对象；超限不生成成功收据。
超限失败，不静默截短数据。`init` 不覆盖请求文件；`simulate` 要求新输出目录，
即使原目录为空也拒绝。失败时保留部分产物作诊断，不生成成功收据。
这不是敌对并发文件写入者的沙箱，也未承诺 OS 级内存硬限制或异步取消。

## 显式物理电压模式

同一个 `-Channel` 构建可以运行：

```powershell
& $sipi channel simulate channel-request.json --output-dir results/channel-physical-run `
  --channel-policy physical-voltage-v1
```

此模式在本仓库 `sipi-pybert-direct/src/physical_channel.rs` 内实现，只接受
`metallic_line`，沿用同一输入 schema。未传选项仍是 PB-02，未知 policy 明确失败。
没有启动外部 Python、PyBERT 或 ADS，也没有另写发射码型、FFT 或接收链路。

- 电压定义为 `Vload / Vhalf_open`，开路源电压为 native TX 的两倍；源电容位于 Rs
  之后，源/负载电容均按差分等效电路值使用，不隐式除以二。
- 使用既有材料传播常数和特征阻抗计算负载电压。DC 单独使用精确稳态电阻极限
  `2*Rl/(Rs + Rdc_per_m*length + Rl)`，不把复数参考阻抗的 power-wave S21 当作负载电压。
- 显式 `frequencyStepHz` 原值保留，所有导出频率键均为 `i * frequencyStepHz`；
  FFT 长度须满足 `N = 1/(df*dt)` 的整数网格校验。未给 df 时使用原生波形样点数。
  `frequencyMaxHz/df`、`impulseLength/dt` 也须为整数；只容纳浮点表示误差，不重采样。
- 最高材料频点不得高于 Nyquist。启用窗口时使用 `0.5*(1+cos(pi*f/fmax))`，末点
  精确为零；高于材料带宽到 Nyquist 的区间补零，不代表测量覆盖或高频外推。
  未加窗口的复数 Nyquist 端点会失败，不静默丢弃其有效虚部。
- kernel 始终从 t=0 保留，不裁切前缀、不按峰值对齐。只有显式 `impulseLength`
  截去尾部，且不得超过 FFT 周期。诊断记录保留长度、尾部能量比例、末四分之一能量、
  标称线时延和 kernel 峰值时刻。
- kernel 仍送入既有零历史、sample-hold 原生链路；用户启用的 TX/RX 处理不会被关闭。
  **有限频带的周期 IFFT 不等于连续时间因果求解**。特别是带宽补零、窗口和截尾，
  都可能使 ADS 的有限边沿物理 Transient 与当前波形不同，不能据原点保留宣称 TD parity。
- 除原有链路资源预算外，本阶段保守预留 `256*N` 字节；这不是操作系统内存硬限制。

`receipt.json` 的 `channel_policy` 明示所选模式。物理模式 `meta.json` 的 schema 为
`sipi.channel.physical-result.v1`，不是默认 PB-02 六键 metadata；其中
`diagnostics.physical_channel` 声明上述数值合同，`acceptance` 保持 false。
新增 `frequency-response.csv` 导出完整原频率网格上的未加窗负载电压传递函数与加窗响应
的实部/虚部；对应完整数组也写入 NPZ。该 CSV 同样绑定到收据哈希。

两种模式均已通过本机“仅复制生成的 `sipi.exe`、移出 checkout、从 PATH 去掉构建工具和
Python”的真实运行测试；程序不调用这些工具或另一个源码仓库。源码构建仍需要前述
构建工具。尚未在另一台干净 Windows 机器上验证系统运行时依赖，也未发布安装包；
本机测试不是跨机器部署、来源/许可审查或发布验收通过的声明。

对本轮 exe 执行 `dumpbin /DEPENDENTS` 还确认了 `VCRUNTIME140.dll` 和 UCRT 动态依赖。
目标机若报这些运行库缺失，需要与 x64 目标匹配的 Microsoft Visual C++ v14
Redistributable，版本不低于构建工具所需版本；这不是要求使用者安装 Rust 或完整 C++
Build Tools。使用[微软官方运行库说明与下载](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist?view=msvc-170)，
不要从第三方 DLL 下载站复制单个文件。本轮没有修改系统或自动安装运行库。

## 显式 Touchstone 与网络级联模式

同一个 `-Channel` 构建支持完整的 Touchstone S 参数网络工作流与多级级联：

```powershell
& $sipi channel init channel-touchstone.json --template touchstone-network
& $sipi channel simulate channel-touchstone.json --output-dir results/channel-touchstone-run `
  --channel-policy touchstone-network-v1
```

此模式由 `crates/sipi-channel/src/network_cascade_v1.rs` 与 `crates/sipi-pybert-direct/src/touchstone_channel.rs` 驱动，支持单文件（.s2p / .s4p）、内联 S 参数文本或解析网络级联：

- **Typed 端口映射**：`portMap` 只接受显式取值，未知或拼错的值是 `invalid_input` 并列出可接受取值（不再静默回落到默认映射）。取值：`tx_plus_rx_plus_tx_minus_rx_minus`（标准，1=TX+, 2=RX+, 3=TX-, 4=RX-；别名 `standard`/`default`）、`tx_plus_tx_minus_rx_plus_rx_minus`（相邻差分对，1=TX+, 2=TX-, 3=RX+, 4=RX-；别名 `adjacent`）、以及自定义映射 `custom:P1,P2,P3,P4`（四个 1 起始的 Touchstone 端口号，例如 `custom:1,3,2,4`，四个端口必须各出现一次）。完整保留 2x2 差分 S 矩阵（$S_{dd11}, S_{dd12}, S_{dd21}, S_{dd22}$），不只取 S21。`meta.json` 的 `touchstone_network.stages[].port_map` 记录 `requested`（请求原值）、`effective`（实际生效的规范化名字）与 `indices_1_based`（四个角色对应的 1 起始端口号）。
- **频域网络级联**：支持 $N \ge 1$ 级网络在频域直接级联（基于精确无求逆的 Redheffer 矩阵星积），不将每段独立转为时域 impulse 拼接，也不使用有理拟合。
- **完整频网与覆盖诊断**：严检频率严格单调递增性，报告 DC（$f=0$）覆盖状态、网格均匀性与对仿真 Nyquist（$f_{Nyquist} = 1/(2\Delta t)$）的覆盖比例。真实 HFSS 导出常从 1 GHz 起扫、没有 0 Hz 点，这种文件现在可用：文件频率轴按仿真网格做**显式复数线性插值**（不按序号对齐）。$0 \le f < f_{\min}$ 的网格点**不是零阶保持**，而是求值同一个去延迟模型 $|S(f)|\,e^{j(\phi_0 - 360°\tau f)}$（见下条 DC 覆盖状态）；在电长通道上把最低实测样本原样搬下去会把一个不同的相量塞进网格——真实 0.25 m ADS 通道上 $S_{21}(1\,\text{GHz}) = 0.956\angle-40°$ 顶替 $S_{21}(0.5\,\text{GHz}) = 0.963\angle+160°$，让 rx 摆幅偏 28 %。`touchstone_network.stages[].resampling` 记录 `method`、`exact_points`、`interpolated_points`、`held_below_band_points`（字段名沿用历史名，语义是**低于频带被外推**的点数，与 `below_band_points` 同值）、`grid_partition_rule`、`held_below_band_rule`、`held_below_band_warning`、`max_measured_gap_hz` 与 `max_abs_error_estimate`（以 Catmull-Rom 三次曲线为参照的残差估计）；三个计数严格划分仿真网格，即 `exact_points + interpolated_points + held_below_band_points == simulation_points`。仿真网格截断到最窄实测频带，绝不外推。
- **插值误差的两个面**：`max_abs_error_estimate` 只比较「线性 vs Catmull-Rom」，而三次曲线走的是**同一根弦**，所以它看不见复数线性插值在电长通道上的弦长衰减（每个实测步进旋转 $\Delta\phi$ 时幅度少 $\cos(\Delta\phi/2)$）。`resampling` 因此另外记录 `max_phase_step_deg`（相邻实测点之间 S21 的最大相位旋转）、`max_phase_step_frequency_hz`、`max_phase_step_threshold_deg`（默认 10°）、`chord_attenuation_estimate_db`，超过阈值时写 `chord_attenuation_warning` 给出显式告警；`max_abs_error_estimate_scope` 说明前者不能当作后者上界的凭据。实测：0.25 m 线、0.05 GHz 步进时每步 20°，弦长衰减 −0.133 dB，而 `max_abs_error_estimate` 只有 0.05 量级。
- **相位混叠（`phase_alias_warning`）**：`max_phase_step_deg` 记录的是旋转的**主值**，所以它在 180° 处饱和，永远不会报告一次真实超过 180°/步的测量。真实 ADS 通道按 0.5 GHz 步进从 0.75 GHz 起抽稀后，每点实际转 −200°，`max_phase_step_deg` 只报 160.0°，而解缠必须先假设网络无源才能决定该步是 −200° 还是 +160°。这种「解码出来的、不是测出来的」信息因此单独记录：`resampling.phase_alias_threshold_deg`（180°）与 `resampling.phase_alias_warning`，后者由 DC 相位拟合的 `aliased_steps` 计数驱动——`aliased_steps > 0` 说明该步被折到因果支，组延迟与 DC 增益的符号都只依赖无源性假设。每个参数的 `aliased_steps` 与 `largest_phase_step_deg` 也写进 `dc_magnitude_extrapolation.stages[].s11/s12/s21/s22`，可直接复核。

  混叠还有一个插值上的副作用：相邻两个实测相量之间旋转超过 180° 时，复数线性插值的**弦会穿过原点**——真实数据上 `0.956∠−40°` 与 `0.954∠−240°` 的弦中点只有 `0.166∠139°`，幅度低 15 dB、相位差 180°，0.5 GHz 抽稀网格上每个仿真点恰好落在弦中点，rx 摆幅因此再偏 −54 %。所以插值按解缠后的步进分两种：步进 ≥ −180° 时仍是原来的弦（逐字节不变）；步进 < −180°（即确实混叠的段）改为**走弧**——幅度线性、相位按解缠后的线性延迟推进，在单位圆上取点。
- **DC 覆盖状态**：`touchstone_network.frequency_grid_coverage` 明确区分测量与合成——`has_dc` 只说明仿真网格从 0 Hz 开始，`dc_measured` 表示确实存在实测 f=0 点，`dc_synthesized` 表示 0 Hz 分箱是合成的，`dc_source_frequency_hz` 给出外推所用的最低实测频率。合成方法是**先剥掉线性相位、再外推到 DC**：对每个 S 参数用最低 2–3 个实测点（`DC_EXTRAPOLATION_POINT_LIMIT` / `DC_PHASE_POINT_LIMIT`）分别拟合 $|S(f)|$ 的直线与展开相位的直线 $\phi(f) \approx \phi_0 - 360°\,\tau f$（最小二乘），得到 $\tau$ 与 $\phi_0$（`phase_fit_deg`，折回 $(-180°, 180°]$），再写入 $S(0) = |S(0)|\,e^{j\phi_0}$。DC 分箱本身仍是实数，虚部恒为 0。$\phi_0$ 是网络自身的属性而不是旋转量：无损线给出 $\phi_0 = 0$，符号于是从物理里出来，而不是靠取某个实测样本实部的符号去猜。`dc_magnitude_extrapolation` 给出 `method`、`points_used`、`points_used_phase`、`value`（$|S_{21}(0)|$）、`phase_fit_deg`、`group_delay_s`、`loaded_transfer_value`（计入源/负载端接后真正写进 DC 分箱的 $|H(0)|$）、`phase_deg` 以及每个 stage 的 S11/S12/S21/S22 复数值（含各自的 `phase_fit_deg` / `group_delay_s` / `points_used_phase`），可直接复算。`dc_method` 保留历史标签 `measured_f=0` / `lowest_measured_frequency_held_at_dc` 以免下游解析器失效，但**实际做法以 `dc_magnitude_extrapolation` 为准**（`method = "linear_phase_deembedded_extrapolation"`）。合成不是静默行为：`dc_synthesized: true` 就写在 `meta.json` 里。少于两个实测频点的文件（例如单点导出）无法定义网格，会以 `invalid_input` 拒绝并在 message 中点名 stage、来源文件与原因。
- **因果约束解缠与失败闭合**：把相邻实测点的相位差折进 $(-180°, 180°]$ 本身是歧义的——步进超过 180° 时，真实的 −200° 会被折成 +160°，拟合斜率因此带上 $+360/\Delta f$ 的偏差、截距带上 $-360 f_{\min}/\Delta f$ 的偏差，一旦截距绕到 ±180° 附近，合成出的 DC 增益连符号一起翻。无源网络的 $\phi(f) = \phi_0 - 360°\tau f$ 只能随频率下降，所以解缠在折叠之后再加一步：`delta > 0` 时减一整圈，把每步压进 $(-360°, 0]$。这一步**假设了网络无源**，所以它必须配上失败闭合：拟合完成后逐项检查 `group_delay_s >= 0`、`group_delay_s <= 1/Δf`（因果支最多能表示每步一整圈）、以及传输参数（S12/S21 与加载电压传递函数）的 DC 极限不得为负——但**只在整圈格点会翻转符号时**才拒绝，判据见下一条。反射参数 S11/S22 的 DC 符号由失配决定，不做此检查。任一条不满足就**拒绝合成**：`meta.json` 写成 `sipi.channel.dc-synthesis-refusal.v1`，带 `status: "refused"`、`dc_bin_synthesized: false`、失败参数、`cause`、`rule`、`remedy`，以及**拟合实际看到的网格**（`measured_step_hz`、`measured_rows`，读的人可以自己复算界），CLI 以退出码 2（`invalid_input`）结束，不产出波形、冲激响应或收据。宁可拒绝也不给错号。注意残差判不了这件事：三个点只剩两个自由度，整圈偏移的斜率与正确斜率对实测相位拟合同样精确（真实抽稀数据上两支残差都是 0.00°），只有物理先验能分辨。
- **负的 DC 通过增益不是错误本身（D1f）**：差分对交叉、变压器反接、连接器反针都会让通过路径整体反号，$S_{21}(0) = -1$ 是真实物理。所以「$\cos\phi_0 < -0.05$ 就拒绝」会误杀合法极性反转。区分「真实反号」与「丢了一整圈」不能看 `aliased_steps`：真实 ADS 通道按 1 GHz 步进从 2.5 GHz 起抽稀后，真实旋转是 −400°/步，折进 $(-180°, 180°]$ 只有 −40°，`aliased_steps` 报 0，可它的 $\phi_0$ 已经绕到 +179.999°，是典型的丢圈。判据是**整圈格点**（`dc_sign_survives_the_turn_lattice`）：一个整圈歧义 $m$ 让 $\phi_0$ 平移 $-360°\,m\,(f_{\min}/\Delta f)$，若 $f_{\min}/\Delta f$ 是整数，平移就是整数圈，$\phi_0$ 的残数不变，符号是**测出来的**，放行并写负值；若不是整数，格点里必有成员越过实轴，符号是掷硬币，拒绝。四个用例验证过这个判据：1 GHz 起 50 MHz 步进（$f_{\min}/\Delta f = 20$，真值 −1）放行；2.5 GHz 起 1 GHz 步进（$= 2.5$，真值 +1）拒绝；0.75 GHz 起 0.5 GHz 步进（$= 1.5$）与 2.5 GHz 起 1 GHz 步进这两个 $\cos\phi_0 \approx 0$ 的用例因为幅度没超过 5 % 容差不进这条分支。
- **组延迟界的拒绝文案要说清是步进不足（D1g）**：`group_delay_s > 1/Δf` 是**测量网格**的性质，不是通道的缺陷——3 m 电缆在 $v = 0.2c$ 下 $\tau = 50$ ns，0.5 GHz 步进只允许每点一整圈（2 ns），网格根本分辨不了这条通道。界本身不放宽（放宽会重新引入整圈歧义），但拒绝文案必须点名：实测步进多少 Hz、这一圈折合多少 ns、这条通道多少 ns 分辨不了、**是网格太粗而不是通道有问题**、需要低于多少 Hz 的步进（或一个实测 f = 0 行）。
- **为什么不能取 `Re(S21)`，也不能取它的符号**：DC 分箱必须是实数，但**实数不等于实部**，**实部也不等于幅度乘一个固定的符号**。在 0.25 m 线上 0.05 GHz 处的 S21 已经转了 20°，取实部会把 DC 增益压低 $\cos(20°)=0.94$ 倍：冲激响应求和从 0.968 掉到 0.732（−24 %），rx 峰峰值偏 27 %。更糟的是用「最低实测点实部的符号」去补幅度：一旦 $|\phi(f_{\min})| > 90°$，整个 DC 增益连符号一起翻掉。把同一份真实黄金文件截到 0.25 GHz（796 行）后 $S_{21}(0.25\,\text{GHz}) = 0.966\angle-100.0°$，实部为 $-0.168$，旧规则给出 $-0.969$，而真实 $S_{21}(0) = +0.968$——整条通道反相。现在的做法见上一条：剥掉线性延迟后再取 $\phi_0$，符号由物理决定。回归测试都跑在真实 ADS 2027 通道（`ads2027_rlgc_0_40ghz_dc.s2p`，801 点 0–40 GHz 含 DC）上，测试时按频率截断派生，不改任何 S 值：
  - `golden_ads_channel_synthesizes_a_real_dc_gain_instead_of_projecting_phase`：只删实测 f=0 行（最低实测点仍在 0.05 GHz，−20°），断言 `sum(channel_impulse) ≈ |S21(0)|`（1e-3）、DC 相位为 0、rx 峰峰值相对差 < 1 %。这个用例**不覆盖**符号缺陷。
  - `golden_ads_channel_recovers_the_dc_sign_past_ninety_degrees_of_rotation`：截到 0.25 GHz，断言 `sum(channel_impulse)` 为正且与 $|S_{21}(0)|$ 相差 < 2e-3、`stages[0].s21.value_re > 0`、S11 的 DC 分箱也为正、`phase_fit_deg ≈ 0`、`group_delay_s ≈ 1.111 ns`，rx 峰峰值与含 DC 变体的相对差 < 1 %。2e-3 而不是 1e-3 是因为该文件的 RLGC 是分段线性表、0.1 GHz 处有拐点，从 0.25 GHz 往上看不见它，线性幅度拟合在这里的固有偏差约 $+1.35\times10^{-3}$；本用例要锁的是符号（旧行为错 2.0），不是第三位有效数字。
  - `grid_points_below_the_measured_band_are_extrapolated_not_held` 与 `resampling_counters_partition_the_grid_exactly`：覆盖 $0 \le f < f_{\min}$ 的外推与三计数严格划分。
  - `aliased_phase_steps_keep_the_dc_sign_on_the_real_ads_channel`：同一份黄金文件抽稀成 **0.5 GHz 步进、从 0.75 GHz 起**（79 行，$f_{\min}/\Delta f = 1.5$，每步真实旋转 −200°），断言 `sum(channel_impulse) > 0` 且与 $|S_{21}(0)|$ 相差 < 5e-3、`phase_fit_deg.abs() < 1`、`group_delay_s ≈ 1.111 ns > 0`、`stages[0].s21.value_re > 0`、`s21.aliased_steps == 2`、`resampling.phase_alias_warning` 非空；同一截断的 0.05 GHz 版本（781 行）作为真值参考，不告警，且两者 rx 峰峰值相对差 < 1 %（实测 +0.008 %）。两个变体都裁到**同一频带上限 39.75 GHz**：黄金文件到 40 GHz，而从 0.75 GHz 起、0.5 GHz 步进的网格只落在 39.75 GHz，不裁齐的话两者差的就不只是抽稀，而是最后 0.25 GHz 的通道——仅这一项就有 3.8 % 的 rx 峰峰值差，足以把真正的回归盖住。5e-3 而不是 2e-3 是因为三点的幅度直线从 0.5 GHz 步进的窗口外推到 0 Hz 会比 0.05 GHz 窗口低约 $3.1\times10^{-3}$（同一 RLGC 拐点），本用例锁的是符号与相位。
  - `an_aliased_sweep_whose_causal_branch_is_impossible_is_refused`：黄金文件按 1 GHz 步进从 2.5 GHz 起（38 行），此时折叠后的实测步进只有 −40°（`aliased_steps` 因此是 0，不能拿它当判据），但真实旋转是 −400°/步，拟合出的 $\phi_0 = +179.999°$、$\tau = +0.111$ ns 都「看起来合理」，因果解缠也救不回来——$f_{\min}/\Delta f = 2.5$ 不是整数，整圈格点会翻符号，失败闭合的 `negative_transmission_dc_gain` 分支据此拦下。断言 CLI 退出码 2、`meta.json` 是 `sipi.channel.dc-synthesis-refusal.v1`（`status: "refused"`、`dc_bin_synthesized: false`、`parameter: "s12"`、`measured_step_hz: 1e9`、`measured_rows: 38`），且没有写出 `waveforms.csv` / `channel-impulse.csv` / `receipt.json`。
  - `synthetic_alias_above_180_degrees_per_step_keeps_a_positive_dc_gain`：合成无损线、每步 −200°（测试内生成，不依赖 fixture 文件），断言 `sum(channel_impulse) = +1`、`phase_fit_deg ≈ 0`、`group_delay_s ≈ 0.5556 ns`、`aliased_steps == 2`。
  - `a_real_polarity_inversion_is_accepted_and_keeps_its_negative_dc_gain`：合成无损线 $\tau = 222.222$ ps 叠加 180° 反号、1 GHz 起 50 MHz 步进（781 行，$f_{\min}/\Delta f = 20$ 为整数），真值 $S_{21}(0) = -1$。断言运行**不被拒绝**、`sum(channel_impulse) = -1`（1e-9）、`stages[0].s21.value_re = -1`、`phase_fit_deg` 在 ±180° 附近、`group_delay_s = 222.222 ps`、`aliased_steps == 0` 且不告警——这里没有折叠过，符号是测出来的。单元层对应 `test_dc_phase_fit_accepts_a_real_polarity_inversion` 与 `test_the_turn_lattice_not_the_alias_counter_decides_the_dc_sign`（后者在 2.5 GHz/1 GHz 的 −400°/步用例上断言 `aliased_steps == 0` 而拟合仍被拒）。
  - `a_coarse_step_over_a_long_delay_blames_the_grid_not_the_channel`：合成 $\tau = 9.997$ ns 无损线，头部非均匀（1.0/1.5/1.6 GHz，随后 2.1 GHz 起 0.5 GHz 步进），无 DC 行。三点拟合窗口看到 1800°/360°/1800° 三步，拟合出 $\tau = 2.90$ ns，超过 0.5 GHz 步进允许的一整圈（2 ns），因此以 `group_delay_beyond_bound` 拒绝。断言退出码 2、`measured_step_hz: 5e8`，`cause` 含「measured step of 500000000 Hz」「one turn (2 ns)」「cannot resolve a 2.900225806451613 ns channel」「the grid is too coarse for the delay, not the channel at fault」「Supply a frequency step below 344800738」，`remedy` 含「denser sweep」，且无波形/冲激/收据。这一条是 D1g 的端到端覆盖：均匀采样的 10 ns 线在 0.5 GHz 步进下每步恰好整圈，折叠后退化为 0°/步，拟合出亚圈延迟而**不会**触发这个界（实测确认），所以非均匀头部是必要的。
  旧的 AEDT fixture 是频率平的，测不出这些缺陷。
- **无损与有界诊断**：使用数值稳定的二次型特征值分解评估离散采样最大奇异值（$\sigma_{max} \le 1$）与互易性差异（$|S_{12} - S_{21}|$），明确区分诊断与验收门。
- **负载传递函数与一次最终 FD-to-TD**：计入源/负载复阻抗端接（含 $R_S, C_S, R_L, C_L$ 寄生）与多重反射，计算全网格 $H(f) = V_{load}/V_{half\_open}$，仅在最终执行一次两边对称实 IFFT，严格保留 $t=0$ 原点，不裁切前缀或峰值对齐。
- **产物与收据**：收据声明 `channel_policy = "touchstone-network-v1"`，`meta.json` 采用 `sipi.channel.touchstone-result.v1` schema，`acceptance` 保持 false；全量导出 `frequency-response.csv`（全部 4 个 S 参数与加载/加窗 $H(f)$）、多级级联节点 `cascade-nodes.csv`、`waveforms.csv`、`channel-impulse.csv`、`report.html` 与 `channel-report.js`。
- **B6 噪声/抖动与眼图统计闭环**：当请求启用 `analysis` 统计选项时，自动输出 `eye-metrics.csv`（眼高、眼宽、电平及 ISI/DCD/PJ/RJ/DJ 抖动分解）、`bathtub.csv`（采样相位维度的 BER 浴盆曲线）与 `eye-contours.csv`（目标 BER 下的 2D 轮廓），并在离线 HTML 报告与 `channel-report.js` 中新增 BER Bathtub 曲线互动浏览视图。
- **B5 接收机自适应训练与可观测寄存器导出**：支持 DFE 显式初态预装（`initialWeights`、`initialValues`、`initialCorrections`）与有限训练窗口（`trainingStartUi`、`trainingEndUi`）；自动导出 `dfe-adaptation.csv`（全时钟 tap 权重演进轨迹）与 `dfe-events.csv`（每个采样事件的 slicer 输入、决策、误差与 bank 更新标志）；并在 `meta.json` 诊断中严格执行训练窗口关闭后的权重不变性零漂移检查（`dfe_training_invariance`）。
- **PAM4 四电平与三眼统计闭环**：支持 IEEE 802.3ck 标准 Gray 编码 PAM4 调制（00, 01, 11, 10）与 3 门限切片判决；自动计算四电平（$V_0, V_1, V_2, V_3$）、三切片门限（$V_{th,\text{lower/mid/upper}}$）、独立三眼高/眼宽（$EH_{\text{upper/mid/lower}}$, $EW_{\text{upper/mid/lower}}$）与最差眼高/眼宽；依标准计算电平失配比率（$RLM = 3 \min(\Delta V) / (V_3 - V_0)$），统计符号误码率（SER）并映射为 Gray 位误码率（BER），相关指标输出至 `eye-metrics.csv` 并在 HTML 报告中展示。
- **多通道串扰（NEXT / FEXT）闭环**：支持 8/12/16 端口多对 Touchstone 文件的差分提取及解析耦合模型；支持配置 1~N 个独立 Aggressor，允许定义独立 PRBS 码型、调制模式、幅度、相对时延/相位及异步时钟频率偏移（ppm 漂移）；通过加载网络求解频域串扰传递函数并执行一次 FD-to-TD 得到感应冲激响应，经时域无混叠线性卷积与叠加生成总串扰噪声波形 `crosstalk_noise_v`；计算集成串扰噪声（ICN / $\sigma_{\text{RMS}}$）、峰峰值（$V_{\text{p-p}}$）与信号串扰比（SCR, dB），并在 HTML 报告中提供直观对比卡片。
- **实测 TX 脉冲响应（Measured TX Pulse Stimulus）闭环**：支持配置实测或通过 TXF-01 拟合提取的单脉冲响应（`measuredPulse`，包含 `pulseResponseV`、采样步长与参考面），通过时域符号线性重叠相加（Overlap-Add, $v_{\text{tx}}[n] = \sum_k s_k \cdot p[n - k \cdot \text{spui}]$）取代生硬的理想矩形保持（Hold）；保证单脉冲输入严格还原原脉冲响应，相继符号以 UI 步长线性叠加并自适应重采样对齐仿真时间网格，为实测发射机与理想发射机在同一物理通道下的眼图与误码对比提供直接闭环。
- **受约束的均衡（CTLE / FFE）网格扫描与自动调优（`sipi channel sweep`）**：在固定物理通道冲激响应与激励下，批量并发评估 CTLE 极点增益档位（$0 \dots 14\,\text{dB}$）与 TX FFE 抽头组合（前驱/主驱/后驱）；严格执行物理能量归一化约束（$\sum |c_i| \le 1.0$ 且主驱占优）；按最差眼高（Eye Height）或 RLM 进行多维降序排序并导出 `sweep-results.csv`，在 `meta.json` 中记录最优候选参数并完成自动调优闭环。扫描内部执行的是普通 native link，**不开启** `analysis.statisticalEye`，所以 `eye_width_ps` 在 NRZ 候选里没有测量值、`rlm` 只在 PAM4 才有：这两列在未测量时写成 `not_measured`（不是 `0.00`），不参与排序，也不参与最优候选判定；`meta.json` 用 `optimalEyeWidthPs: "not_measured"`、`eyeWidthMeasuredCandidates`、`rlmMeasuredCandidates` 与 `unmeasuredMetricPolicy` 说明这一点。`rankingMetric` 选择 `rlm` 而调制不是 PAM4 时直接以 `invalid_input` 拒绝，而不是给出全 0 排名。`--channel-policy` 与 `simulate` 语义一致：`touchstone-network-v1` 要求 touchstone 通道，其它策略遇到 touchstone 通道同样走网络解析。
- **IBIS-AMI 规范模型执行网关（`sipi ami run`）**：支持加载执行符合 IBIS 5.0~7.2 标准的 Windows x64 动态链接库（DLL）；实现标准 C 语言 FFI 接口隔离（`AMI_Init`、`AMI_GetWave`、`AMI_Close`）；自动解析与绑定 AMI 树形参数文本，注入冲激响应矩阵与发射/接收波形向量，支持模型内部自适应时钟提取并导出 `clocks.csv`、输出波形 `waveform_out.csv`、回传参数文本 `parameters_out.txt` 与可复核收据 `receipt.json`。
- **三大经典 SI/PI 对照基准套件**：
  - **S 参数频域基准**：微带线高频衰减（趋肤效应与介质损耗）、过孔/残桩 15 GHz 陷波深度（>20 dB）与 Q 值解析提取，以及 4 端口平衡/不对称差分过孔的全量 16 项混合模 S 矩阵转换（$S_{dd}, S_{cc}, S_{cd}, S_{dc}$）。
  - **DDR 内存总线基准**：DDR4-3200 与 DDR5-6400 DQ 链路模型（含控制器驱动、PCB 传输线、DIMM fly-by 残桩与 DRAM 焊球 $C_{\text{in}}$ 寄生），实现基于 JEDEC JESD79-4 / JESD79-5 规范的 $V_{dIVW} \times T_{dIVW}$ 接收端禁区掩模合规判定、压摆率提取，以及 4-Tap DFE 均衡开眼验证。
  - **瞬态与电源完整性（TDR / PDN）基准**：TDR 反射系数与特征阻抗剖面重构 $Z(t) = Z_0 \frac{1+\Gamma(t)}{1-\Gamma(t)}$，以及多阶去耦电容（散装、中频与高频 MLCC，含 ESR 与 ESL 寄生回路电感）并联抗谐振阻抗峰 $Z(f)$ 与核供电轨动态大电流阶跃电压下陷（Voltage Droop）与阻尼振荡瞬态仿真。


三大基准的从零复现与报告生成详见 [SI/PI 基准测试复现指南](sipi-benchmarks-reproduction.md)。
## 验证与边界

```powershell
cargo test --locked -p sipi-cli
cargo test --locked -p sipi-cli --features pybert-direct-integration
python -B tools/test_build_windows.py
```

集成测试从实际 `sipi` 子进程取得结果，与同一输入直接调用 owning Rust workflow 的
`meta.json`、`arrays.npz` 做逐字节比较，并逐位检查 CSV 中每个 f64 值。
另覆盖真实 metallic line、impulse + TX/RX FFE、输入错误/资源超限/未知字段、
重复 typed 字段、拒绝覆盖、HTML 转义与写入预算、收据哈希、默认 feature 隔离，以及仅复制 exe、
移出 checkout、从 PATH 去掉 Rust/Python 后的真实仿真。
物理模式另检验 5 cm 无损匹配线的 250 ps 原点延迟、全波形逐点值、频率键逐位一致、
独立 ABCD/零长度 RC 方程、强衰减有限值及错误频率/时间网格的拒绝。

这些测试证明连接和导出没有改写数值，**不证明 ADS parity 或上游全工作流 parity**。
`sipi-pybert-direct` 保留独立 workspace 和既有 NOTICE；根 workspace 的 `exclude` 只是
允许显式可选依赖连接，不是许可决定或 release promotion。默认能力认证、冻结账本和
历史 source/hash 门不被更新为通过。发布前仍需独立审核候选构建的依赖和来源边界。

## 仍需推进

1. 将分层 ADS bench 的 candidate 改为本仓库实际 `sipi` 输出，绑定请求、exe 和原始 ADS dataset，
   保留全量点对点误差，不把此前外部 PyBERT 结果当成 SIPI 的通过证据。
2. 将通道输入质量、S 参数加载/参考面等工作流接入统一入口，不用 matched-S21 小切片替代完整 channel。
3. 继续处理已记录的 B2/B3 因果启动、B4 Transient 差异、B5 训练/CDR 和后续眼图/噪声覆盖。

TX Linear Fit 保持辅助工具；原 PyBERT 仓库的新增功能和研究图表不再作为另一套产品入口交付。

### 离线报告全时段浏览验证

本轮输出位于 `results/channel-native-browser-20260909/{compat,physical}/`。
两种模式分别用修改前冻结的 exe 与新 exe fresh 运行相同请求；`request.json`、`meta.json`、
`arrays.npz`、全部数值 CSV 逐字节一致。只改变显示、报告数据及其收据，不改变仿真内核。
`cargo test --locked -p sipi-cli` 为 49 项通过，启用 `pybert-direct-integration` 后为 60 项通过。
两模式各在 1440x1000、390x844 检查完整嵌入数据与 CSV 的 f64 精确一致性、最后样点、
单点窗口、边界/空输入、阶段开关、指针游标、绘图投影、禁用 JS 的静态显示及非空像素。

ADS 校验器同时严格识别旧静态报告和新报告的工件集合，不接受缺失脚本、额外工件或未知
显示策略。新 exe 的 `matched-native-grid` 双重复 ADS smoke 已完整复核，但只是单例连接
检查，`complete_bench_verified=false`；旧 v3 全七例的 14 次运行也已用新校验器复核，原有
`numerical_status=failed` 保持不变。本轮没有用报告升级替代 B0-B7 的剩余数值工作。

## 本仓库 ADS 对照入口

2026-09-09 已将独立物理通道 bench 接到实际 `sipi.exe channel simulate`，不再用外部
PyBERT 的输出充当 SIPI candidate。它属于开发诊断，不是 PB-02 compatibility 验收或发布门。
本次 fresh 对照的 7 个案例均未全部通过，详见
[数值诊断记录](channel-native-ads-diagnostics-20260909.md)。

特别注意：当前 PB-02 legacy 频率网格分支会裁切 impulse 并重置其原点；其波形时间轴
不能直接当作物理传播时延。复数 RC 参考阻抗下的 power-wave 归一化也不应直接等同于
实际负载电压。这些现有数值行为在本轮保持不变，没有为了通过 ADS 而平移或缩放结果。

```powershell
$ads = 'C:\Program Files\Keysight\ADS2026_Update1'
$python = Join-Path $ads 'tools\python\python.exe'
$sipi = '.\target\x86_64-pc-windows-msvc\release\sipi.exe'
& $python -X utf8 tools/run_channel_native_ads_bench.py init channel-bench.json
& $python -X utf8 tools/run_channel_native_ads_bench.py run channel-bench.json `
  --output-dir results/channel-ads-new --sipi $sipi --ads-root $ads --timeout 1800
& $python -X utf8 -B tools/verify_channel_native_ads_bench.py results/channel-ads-new `
  --output results/channel-ads-new/verification.json
```

对照物理模式时，改用新 plan 和新输出目录，不能复用默认模式的结果身份：

```powershell
& $python -X utf8 tools/run_channel_native_ads_bench.py init channel-physical-bench.json `
  --channel-policy physical-voltage-v1
& $python -X utf8 tools/run_channel_native_ads_bench.py run channel-physical-bench.json `
  --output-dir results/channel-physical-ads-new --sipi $sipi --ads-root $ads --timeout 1800
```

两种 candidate 使用相同的 7 例、ADS 参考、完整采样键和原门限。物理模式额外报告
`physical_vs_voltage_transfer`，将未加窗的真实负载电压传递函数与 ADS AC 比较；
`physical_vs_kernel_dtft` 仍检查实际截尾/加窗 kernel，TD gate 仍比较全部原始启动样点。
不以原始传递函数通过替代 kernel 或 TD 的失败。

校验器对物理模式另列 `declared_transform_diagnostic`：从重新读取的 ADS AC 参考出发，
按请求的窗口、补零、IFFT、截尾和零历史 sample-hold 重建 kernel 与波形，逐点定位
数值实现和带宽/启动合同的差异。该诊断不改变原 bench gate，也不是 ADS Transient 求解结果；
即使它全部通过，原 TD 失败仍保持失败。

需要本机有效 ADS 安装及许可证。工具使用已安装的 ADS Python、Keysight dataset SDK、NumPy
和 Matplotlib；不下载安装依赖，不使用另一个 PyBERT 仓库。Python 仅承载 ADS bench，
不是 `sipi.exe` 的运行依赖。没有 ADS 时仍可使用前述原生仿真入口。

`init` 不覆盖已有 plan，`run` 要求新的输出目录。可重复指定 `--case NAME` 做定位，
但子集不会标成完整 plan。每个案例固定跑两次，逐个原始数组比较重复性。数值不通过或
运行失败都返回非零；以 `result.json` 中的完整 gates 和各 case 的 `error` 区分原因。
校验器只核对已产生的证据，不重新运行仿真；校验通过不等于数值对照通过。

此前 v1 对照的校验包含输入/执行文件哈希、原始 ADS dataset 重新导出、完整 CSV 原值、原生数组、
时钟关系、全部 96 个 gate 及重复性。误差图只用于显示，不代替 CSV；所有图显示全部
配对点，频域对数误差图的显示下限不参与判定。

上文“仍需推进”第 1 项的 candidate 连接和逐点导出已经完成；物理参考合同、自检失败和
各层数值差异仍需继续处理，不能将第 1 项整体标为数值验收完成。

### ADS 参考 v2

此前 `init` 生成 `sipi.channel.ads-physical-bench.v2`，当前默认已升级为下述 v3；
原 v1/v2 plan 仍可执行和复核，不会被隐式迁移。v2 用 ADS 原生 TL 的 RLGC 映射替换有损 W_Element；仅零频点使用
独立稳态电阻电路，原线模型 DC 输出另列为诊断。全量 CSV 的 `reference_solver`
逐点说明参考来源，`ads_raw_line_h_re/im` 保留原线输出。门限、码型和时间键规则不变。

本机 v2 的 8 个材料 AC 控制已通过完整网格自检，但完整 7 例 SIPI/ADS 矩阵仍未通过：
此前 PB-02 candidate 为 1 例通过、5 例数值失败、有损 Transient 1 例在 300 秒上限超时。
这些不是发布验收，详见 [v2 诊断](channel-native-ads-diagnostics-20260909.md#参考模型-v2-续进)。
后续物理模式的完整 14 次运行已完成：7 例原始负载电压频域全部通过，但整例仍是
1 例通过、6 例 TD/kernel 数值失败，见[物理模式诊断](channel-native-ads-diagnostics-20260909.md#显式物理模式-v1)。

校验不完整运行时，默认仍失败。仅检查已经完成的工件可显式使用：

```powershell
& $python -X utf8 -B tools/verify_channel_native_ads_bench.py results/channel-ads-new `
  --output results/channel-ads-new/completed-runs-verification.json --allow-incomplete
```

此时必须同时读取 `verification_scope`、`incomplete_cases`、`all_plan_cases_selected`
和 `complete_bench_verified`，不能把进程退出 0 或完成子集的校验当作全矩阵验收。

### ADS 参考 v3 与独立控制

当前 `init` 生成 `sipi.channel.ads-physical-bench.v3`。v2 在材料表节点的 AC 自检通过，
但节点之间和带外的表格近似并不等于原解析材料定律，不能据此认定其 Transient 参考充分准确。
v3 在 ADS 请求的频率上直接计算解析 R/L/G/C，保留同一 TL 映射、独立 DC 电路和原始线输出。
仅参考求解精度改为更严格的电压/电流容差、`TruncTol=0.1`、`ChargeTol=1e-22`、
`MaxTimeStep=dt/16`；双方码型、电路、时间键和比较门限不变。

独立检查参考，不启动 SIPI candidate：

```powershell
& $python -X utf8 tools/qualify_channel_ads_reference.py run channel-physical-bench.json `
  --output-dir results/channel-reference-new --ads-root $ads
& $python -X utf8 tools/qualify_channel_ads_reference.py verify results/channel-reference-new `
  --output results/channel-reference-new/verification.json
```

标准七例计划扩展为 11 组 AC 控制与 5 组可用精确解的 TD 控制，每组重复两次。
AC 保留全部原始频率键，增加全部相邻中点、低频及至 4.096 THz 的带外抽查。
名义探针与既有键仅相差几个浮点单位时不重复插入，原始键不改，求解输出仍逐位核对。
TD 对照原零历史、原有限边沿的纯延迟/反射或单 RC 精确解，覆盖完整原始采样网格，
不做插值、对齐、缩放或启动点丢弃。双电容/有损线没有被冒充为已有精确 TD 控制。

`verify` 重新读取 ADS dataset，逐项核对执行网表、全部导出数组、完整 CSV、门限及双重复。
该控制工具要求完整七例计划，不接受案例子集冒充标准资格检查。
失败或不完整的控制不会升级为通过，输出始终 `acceptance=false`。
这些是参考模型的限定资格检查，不替代真正 SIPI/ADS 七例矩阵，也不证明全部带宽、
所有电路或完整链路已经通过。严格有损 Transient 可能耗时较长，前述完整七例矩阵命令
显式给出每进程 1800 秒上限；独立参考控制的单次进程上限为 180 秒。
超时仍保留失败，不能用 AC 控制补齐缺失 TD。

**当前 v3 有损 Transient 仍未通过卷积自检。** fresh 七例矩阵虽已完整运行两次，
有损 TD 最大差反而扩大到约 1.075 V。ADS 自身导出的原始频谱与实际卷积频谱亦明显不同，
因此不能把这个数字认定为 SIPI 的独立误差。详情见
[卷积响应诊断](channel-native-ads-diagnostics-20260909.md#v3-完整矩阵与卷积响应诊断)。
`oracle_contract_passed` 是历史保留字段，仅对应 `ads_vs_material_equations` 的 AC 网格检查，
不是整套 Transient 参考资格；新报告明确标为 `ADS AC material control`。

### ADS 卷积频谱诊断

本仓库的 `tools/diagnose_channel_ads_convolution.py` 复用同一 v3 网表生成器、ADS worker
和 SDK 校验器，不依赖外部 PyBERT checkout。它是 ADS bench 的开发工具，不是另一个
Channel 产品入口，也不增加 `sipi.exe` 的运行时依赖。

```powershell
& $python -X utf8 -B tools/diagnose_channel_ads_convolution.py run channel-physical-bench.json `
  --case lossy-metallic --output-dir results/channel-convolution-new --ads-root $ads
& $python -X utf8 -B tools/diagnose_channel_ads_convolution.py verify results/channel-convolution-new `
  --output results/channel-convolution-new/verification.json
```

默认依次执行 `adaptive`、`bounded125mhz`、`bounded31mhz`，每组两次 fresh 运行。
也可重复传入 `--profile` 选择明确的诊断设置；选择范围完整写入 plan，不冒充全矩阵验收。
固定间隔组保留 4.096 THz 上限，分别使用 125 MHz / 31.25 MHz 频率间隔与
65536 / 262144 的 `ImpMaxPts`。原电路、材料、源定义、求解容差及比较门限不改。
仅表征 StopTime 改为第一条源边沿之前的 100 ps，并开启 `ImpSaveSpectrum`。
第一条边沿过早的输入、旧版本参考、无卷积的 lossless TLIND、重复或缺失案例会明确拒绝。

- 全部 16 个元件复数分量分别比较 ADS 原谱与实际卷积频谱，保留全 ADS 网格与原 bench 网格的门限结果。
- `original-frequency-pointwise.csv` 为每个分量保留全部原频率键，记录原值、实际值、误差、门限及通过标记。
- 不存在精确 ADS 频率键时，CSV 保留该行但数据留空，JSON 明示缺失键，原网格 gate 不计算；不插值或对齐。
- 单独核对 raw loaded AC，包括原始 DC 点，不用独立 DC 电路替换掩盖线模型偏差。
- `verify` 重新读取全部 dataset 表与原始数组，重建网表，重算全部门限、CSV 和双重复。

`run` 数值失败或不完整返回非零；`verify` 退出 0 只代表证据完整且复算一致，
必须另读 `numerical_passed`。两者都不启动 SIPI candidate，始终 `acceptance=false`。
本轮实跑的三组均未合格，不能据此启动有损 TD 验收声明。详见
[原始频率键与两端口控制](channel-native-ads-diagnostics-20260909.md#原始频率键与两端口控制)。

另有显式的带宽隔离配置 `bandwidth8192ghz` / `bandwidth16384ghz`，固定 125 MHz
间隔，只把表征上限改为 8.192 / 16.384 THz；它们不会加入默认三组或自动重复扫描。
两组双重复均已实跑、SDK 复核，原网格最大误差没有收敛到原门限。
这些冻结配置中保留的 `ImpMaxPts` 不是经过证明的内存硬上限，也不据此推断现代 ADS
支持该历史参数；官方 2011 手册已将其列入 obsolete 控制。

**导出频谱诊断不能单独证明实际时域传递函数，也不是全部参考资格的充分条件。**
新的直通、分数延迟和单 RC 解析控制已把 AC、原采样键与全部 ADS 原生时点分开检查。
详见[带宽隔离与精确时域控制](channel-native-ads-diagnostics-20260909.md#带宽隔离与精确时域控制)。

已完成这五个控制的四档时间步长研究：`dt/16`、`dt/64`、`dt/256`、`dt/1024`，每例各两次。
原始 1024 个观察键从 `dt/256` 起全部过门限，但分数延迟叠加 RC 的原生时点在 `dt/1024`
仍有超差；原门限、失败和源电路全部保留，不继续加档扫描，不据此认定有损参考或 SIPI
时域验收通过。详细全原生时点结果见下述诊断文档的时间步长收敛记录。
