# test262 接入

rENDER 的 JavaScript 一致性门禁使用官方 [tc39/test262](https://github.com/tc39/test262) 测试，并固定到：

```text
5ef1e5723be95296f36afb0386676fed0205869c
```

该 revision 对应 2026-07-29 的 `main`。固定 revision 是必要条件：上游测试持续变化，未固定版本的 pass/fail 数字不可比较。

## 运行

在仓库根目录执行：

```bash
cargo test --release -p render-core --test test262 pinned_test262_manifest_reports_a_real_baseline -- --ignored --exact --nocapture
```

全量测试默认标记为 `#[ignore]`，因此 `cargo test --workspace` 只运行 runner 自身的 10 个自测，不会在 debug profile 下扫描全部 103,199 个变体。这个区分是必要的：生成的 RegExp property-escape 用例在 debug 下会超过每文件 30 秒的硬超时，在 release 下则远低于它（本机 `ASCII.js` 实测 debug 40 秒、release 7.5 秒）。`tools/check.sh` 和 CI 以 release 运行全量门禁，记录的数字也来自 release。

runner 默认使用逻辑 CPU 一半、最多 8 个隔离 worker。协调器逐文件动态派发任务；每个 worker 拥有独立进程、DOM 和 Runtime。单文件超过硬超时，或 worker 出现 panic/崩溃时，协调器会终止该进程、记录 `timeout`/`crash`，再启动新 worker 继续队列，避免一次异常中断整轮扫描。

可使用以下环境变量控制执行：

- `RENDER_TEST262_WORKERS`：worker 数量；
- `RENDER_TEST262_TIMEOUT_SECS`：单个官方测试文件的硬超时，默认 30 秒；
- `RENDER_TEST262_RUN_DIR`：结果目录；再次使用相同目录会读取 `completed.txt` 和 `results.tsv`，从未完成文件继续；
- `RENDER_TEST262_MAX_FILES`：仅用于 runner 冒烟测试和吞吐基准，不可用于报告全量通过率。
- `RENDER_TEST262_PATH_PREFIX`：仅运行指定测试目录，例如 `language`、`built-ins/Array`；与 `MAX_FILES` 组合时先过滤再截断。

Linux CI 将同一个排序清单按文件索引取模分成 4 个互斥分片（同时最多 2 个 Linux
分片 runner，每个 runner 固定 2 个 worker）。原来的 2 分片仍多次遇到外部 runner
shutdown；此调整减少单 runner 工作量，并不证明已解决根因。所有 53,869 文件、
103,199 个正常变体和 264 个 baseline 桶仍属于同一个全量门禁：每片完成并验证
精确文件/变体清单，aggregate 校验 pin、源码 SHA、分片数量和索引，拒绝缺失、
重复或不完整记录，再统一沿用原 baseline 阈值。Windows 仍独立全量运行；单文件
30 秒和脚本 5,000 万步预算均不变，旧 timeout/crash 记录口径不变。

`RENDER_TEST262_DIAGNOSTICS=1`（Linux CI 分片启用）在开始、每 15 秒及结束
输出完成数量、最近正常完成的文件、各活跃 worker 的公开用例路径/耗时及 Linux
RSS/HWM、可读时的 cgroup 内存/OOM 数值。资源计数不可读时显示缺失，诊断不
改变测试结果；这些数据用于区分固定用例、长期内存增长和外部 runner 中断，不
把外部中止误报为引擎 fail，也不把丢失分片当通过。

runner 递归发现固定 revision 的 `third_party/test262/test/**/*.js`，当前共 53,869 个官方 JavaScript 文件。每个测试使用新的 `Dom` 和 `JsRuntime`，并将结果分为：

- `pass`：测试按 test262 元数据完成；
- `fail`：出现意外异常、解析失败或 negative 期望不匹配；
- `skip`：清单或测试结构本身不应作为独立用例执行，例如 `_FIXTURE`；
- `unsupported`：测试需要当前引擎尚未实现的模块、异步 `print` 完成协议或其他 host 能力；
- `timeout`：单个官方测试文件超过硬超时；
- `crash`：隔离 worker 在完成当前文件前异常退出。

最终目标是固定 revision 下所有适用变体 100% 通过；`skip` 必须由官方测试结构决定，`unsupported` 必须有明确的尚未实现规范能力，且两者都不是终态。摘要同时按 `language`、`built-ins`、`intl402`、`annexB`、`staging` 等顶级目录分层，避免总通过率掩盖关键语言能力。

runner 已实现的执行骨架遵循官方 `INTERPRETING.md`：

1. 解析 `/*--- ... ---*/` frontmatter；
2. `raw` 用例不注入 harness、不改写源码、只运行一次；
3. 普通用例按 `flags` 生成 sloppy/strict variant；
4. 默认 `assert.js`、`sta.js` 预编译一次，并在每个测试的独立 Realm 中按顺序执行；
5. 测试脚本与 harness 分开编译和执行，strict directive 只作用于测试脚本；
6. parse-negative 先编译测试脚本，避免 harness 初始化错误污染预期解析结果；
7. 核对 `negative.phase` 与错误类型；
8. `module`、`async` 和 `_FIXTURE` 先显式分类，不伪造通过率。

2026-10-22 在 release profile 下完成的全量基线（默认 worker 数，865.67 秒）：

```text
files=53869
variants=103199
pass=90765
fail=12127
skip=294
unsupported=7
timeout=6
crash=0
```

分类计数：

```text
annexB:    pass=1209  fail=168   skip=0   unsupported=0 timeout=0 crash=0
built-ins: pass=42938 fail=4361  skip=3   unsupported=7 timeout=0 crash=0
intl402:   pass=162   fail=6552  skip=0   unsupported=0 timeout=0 crash=0
language:  pass=43799 fail=694   skip=283 unsupported=0 timeout=0 crash=0
other:     pass=230   fail=2     skip=0   unsupported=0 timeout=0 crash=0
staging:   pass=2427  fail=350   skip=8   unsupported=0 timeout=6 crash=0
```

检查入的 `crates/render-core/tests/test262-baseline.tsv` 已按这次 release 运行重建（264 个桶，90,765 pass），门禁输出 `264 buckets ok`。此前的检查入基线为 47,116 pass（2026-10-09，提交 `cba591c`）。从那时到本次运行之间有 228 个提交修复了解析器、内建对象和 async 用例；release 运行又避免了 debug 下 RegExp property-escape 的假超时。这次提升是两者共同作用，不能全部归因于运行 profile。旧基线文件合计 98,096 个变体，当前 runner 记录 103,199 个；固定 revision 未变，差异来自 runner 对 module/async/fixture 用例的分类与执行口径变化（例如 `async` 用例不再一律记为 unsupported）。

当前最大的失败簇是 `intl402`（6,552 fail）和 `built-ins` 的 `unexpected Throw`/`Type`/`Reference`；`language` 只剩 694 fail。6 个 timeout 全部在 `staging`，crash 为 0。

这只是固定 revision、当前 runner 和当前引擎边界下的工程基线，不是完整 ECMAScript 合规率。后续以失败簇为单位修复，禁止按具体测试路径写特判。基线文件是回归地板：任何桶的 pass 不得低于该次记录。

全量扫描不应因普通 `fail` 或 `unsupported` 中断，而是输出真实总量、分类计数、失败簇和有限样本，作为适配优先级依据；但引擎 panic、资源失控或 runner 基础设施错误必须使扫描失败。严格回归门禁仍需从全量结果中维护已支持集合，确保已经适配的语义不会退化。不得把支持集合的通过率描述为完整 test262 通过率。

## WeakMap / WeakSet 局部性能与剩余语义缺口

固定 revision 的 WeakMap 281 个变体、WeakSet 170 个变体在对象标识索引优化前后
保持完全相同的分类结果（分别 279 pass / 2 fail、168 pass / 2 fail；失败均为
构造器跨 Realm 原型身份不一致）。这 451 个变体不是全量 test262 结果。

官方 `staging/sm/regress/regress-1507322-deep-weakmap.js` 的旧实现两个变体均
timeout。对象索引和避免复制 entry vector 后，在相同 release profile 及 30 秒
单文件硬超时下，两变体完成为真实 fail（`callee.gc` 不存在或不可调用），
无 timeout、crash；通过数不变。不能把这个性能修复报告为 WeakMap GC 语义通过。

下一步：实现真实 `$262.gc` host hook 和弱集合 ephemeron reachability fixed-point，
使死键/值正确回收并同步派生索引；当前 collector 仍强标记 weak collection
entry vector。禁止用空 hook、按测试路径特判或删除用例改变判定。继续单独追踪
跨 Realm 构造器原型语义；本轮不修改全量 baseline。

## String replacement 内存安全

四分片 Linux CI 的活跃 worker 诊断定位到了 `staging/sm/String/replace-math.js`：
一个约 1 Mi UTF-16 unit 捕获被模板中的 32,768 个 `$1` 引用扩张，原实现
反复复制 capture 并无界累积输出，worker RSS 曾升至约 14.4 GiB，随后 runner
终止。不能把这种中止视为随机基础设施失败。

`replace`、`replaceAll`（literal 与 RegExp）现共用带 checked 长度/pre-allocation
检查的 GetSubstitution 输出路径，遵守原 repeat/pad 的 materialization cap
（16,777,216 个 UTF-16 units），超过时抛出可捕获 RangeError；实际 callback、
named capture getter 和 ToString 仍按所需顺序执行，异常清理 RegExp 临时根。
没有按测试路径特判，也没有修改测试超时或 baseline。

同一 release-mode 官方文件、1.25 GiB 地址空间上限：原 worker 分配 1 GiB
时 abort（峰值 588,684 KiB，两个变体 crash）；修复后 direct worker 峰值
92,940 KiB、0.287 秒，sloppy/strict 均真正 pass。相关 350 个其他官方
变体结果逐条对比，无新增失败：String.replace 108/108 和 RegExp Symbol.replace
138/138 保持 pass，literal replaceAll 额外修复 8 个 coercion/empty callback
变体，staging replaceAll 额外修复 2 个变体；2 个既有自定义 Symbol.replace
接收者语义失败仍未解决。局部结果不是 Linux 全量门禁已通过的声明。

## 更新固定版本

不要直接跟随 `main` 修改基线。更新版本时：

1. 修改 `tools/fetch-test262.sh` 中的 `TEST262_REVISION`；
2. 运行脚本重新下载官方归档；
3. 审查 manifest 路径是否仍存在；
4. 运行 test262 集成测试并记录新摘要。
