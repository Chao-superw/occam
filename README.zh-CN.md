<div align="center">

# Occam

**Parse at the boundary. Trust the core. Cut everything else.**  
**在边界做解析，在核心信类型，多余防御全砍掉。**

专为 AI 辅助编码打造的静态裁剪引擎与 Agent Skill：精准清除大模型生成的过度防御判空、套娃透传函数、复制粘贴代码块与静默吞错，同时完整保留真实的系统边界校验。

[![CI](https://img.shields.io/github/actions/workflow/status/Chao-superw/occam/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/Chao-superw/occam/actions/workflows/ci.yml)
[![npm](https://img.shields.io/npm/v/occam-code?style=flat-square&color=cb3837&label=npm)](https://www.npmjs.com/package/occam-code)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](./LICENSE)
[![Rust](https://img.shields.io/badge/built_with-Rust_%2B_Tree--sitter-dea584?style=flat-square)](./Cargo.toml)
[![Languages](https://img.shields.io/badge/languages-TS%2FJS_%C2%B7_Python_%C2%B7_Go_%C2%B7_Rust_%C2%B7_Java-2ea44f?style=flat-square)](#多语言覆盖范围)

[English](./README.md) · **简体中文**

[痛点背景](#痛点背景) · [直观效果](#直观效果) · [工作原理](#工作原理) · [快速上手](#快速上手) · [真实仓库评测](#真实仓库评测) · [命令行参考](#命令行参考)

<br>

<img src="./assets/before-after.svg" alt="Occam AST 边界裁剪前后对比" width="100%">

</div>

---

## 痛点背景

用 AI Agent 写代码有个很难根治的通病：**不管代码处在调用链的哪一层，模型都习惯性塞满防御逻辑**。哪怕外部输入在入口处已经过 Zod、Pydantic 或 HTTP Handler 严格校验，到了内部第二层、第三层的强类型函数里，大模型依然会顺手写出：

- 对非空强类型参数反复判空与验类型（`if (x === null || typeof x !== 'string') return ''`）
- 只在内部调了一次、原封不动转发参数的套娃透传函数
- 在相邻函数之间整段复制粘贴四五十行的状态恢复或异常处理样板代码
- 用 `try { ... } catch { return 0 }` 包裹纯内部计算，把本该立刻暴露的 Bug 变成静默脏数据
- 把下一行代码逐字翻译一遍的废话注释（`// 检查 used 是否大于等于 limit`）

在 `CLAUDE.md` 里写「不要过度防御」一旦遇到长上下文就会失效；传统 Linter（ESLint / Ruff / Clippy）也管不了这件事——因为**同样一句 `if (!x) return null`，写在 HTTP 路由入口是必需的安全校验，写在已校验的内部核心层才是垃圾代码**。

Occam 用 Rust + Tree-sitter 在毫秒级构建跨函数调用图，计算每个函数距离系统边界（HTTP/RPC 入口、CLI 参数、外部 I/O、导出 API）的调用深度，结合编译器严格模式（如 `tsconfig.json` `strictNullChecks`）、泛型与变量重赋值分析，给你的 Coding Agent 输出一份精确到行号的裁剪清单。

---

## 直观效果

假设 Agent 刚写完一段开启了 `strict: true` 的 `src/quota.ts`：

```ts
// 外部 HTTP Header 入口：rawHeader 直接来自不可信的 Request.headers.get()
export function parseQuotaHeader(rawHeader: string | null, rawOverride?: string): number | null {
  if (rawHeader === null || rawHeader.trim() === '') return null
  const [limit, used] = rawHeader.split(':').map(Number)
  if (!Number.isFinite(limit) || !Number.isFinite(used)) return null
  const bonus = rawOverride ? parseBonusSilently(rawOverride) : 0
  return forwardRemainingCalc(limit + bonus, used)
}

// Helper function to forward the quota calculation
function forwardRemainingCalc(limit: number, used: number): number {
  return computeRemaining(limit, used)
}

function computeRemaining(limit: number, used: number): number {
  if (limit === null || limit === undefined || used === null || used === undefined) return 0
  if (typeof limit !== 'number' || typeof used !== 'number') return 0
  try {
    // Check if used is greater than limit
    if (used >= limit) return 0
    return limit - used
  } catch (err) {
    console.error('unexpected math error', err)
    throw err
  }
}

function parseBonusSilently(rawJson: string): number {
  try {
    return (JSON.parse(rawJson) as { bonus?: number }).bonus ?? 0
  } catch {
    return 0
  }
}
```

执行 `occam analyze --diff`：

```text
occam — Parse at the boundary. Trust the core. Cut everything else.
scope: git diff HEAD | files: 1 | functions: 4 | lines: 35
candidates: 6 L1 (safe auto-trim) | 1 L2 (contract / structural review)

OCC-001 [L1] src/quota.ts:10-10 — Code-narrating comment restates syntax
OCC-002 [L1] src/quota.ts:11-13 [pub_dist=1] — Premature indirection: `forwardRemainingCalc` purely forwards to `computeRemaining` (1 call site)
OCC-003 [L1] src/quota.ts:16-16 [pub_dist=2] — Over-defensive internal guard (`RedundantNullCheck`) inside `computeRemaining`
OCC-004 [L1] src/quota.ts:17-17 [pub_dist=2] — Over-defensive internal guard (`RuntimeTypeCheck`) inside `computeRemaining`
OCC-005 [L1] src/quota.ts:19-19 — Code-narrating comment restates syntax
OCC-006 [L1] src/quota.ts:22-25 [pub_dist=2] — Pointless `CatchLogAndRethrowSame` wrapper in `computeRemaining`
OCC-007 [L2] src/quota.ts:31-33 [pub_dist=1] — Error-masking `SilentFallbackReturn` (`catch { return 0 }`) in `parseBonusSilently`
```

在你的 Agent 对话框里输入 `/occam`：
1. **入口函数 `parseQuotaHeader` 分毫不动**——Occam 知道它是处理 `string | null` 的外部边界（`pub_dist=0`）。
2. **`OCC-001..006`（`L1`）自动切除**，随后自动调用 `occam verify` 跑项目编译和单测（`tsc --noEmit`、`bun test`、`cargo test`、`pytest`、`go test` 等），确保零回归：

```ts
export function parseQuotaHeader(rawHeader: string | null, rawOverride?: string): number | null {
  if (rawHeader === null || rawHeader.trim() === '') return null
  const [limit, used] = rawHeader.split(':').map(Number)
  if (!Number.isFinite(limit) || !Number.isFinite(used)) return null
  const bonus = rawOverride ? parseBonusSilently(rawOverride) : 0
  return computeRemaining(limit + bonus, used)
}

function computeRemaining(limit: number, used: number): number {
  return used >= limit ? 0 : limit - used
}
```

3. **`OCC-007`（`L2`）绝不擅自暗改**——删掉 `JSON.parse` 外层的 `catch { return 0 }` 会改变遇到非法 JSON 时的对外返回语义，Agent 只会列出 `Before -> After` 方案等你拍板。

---

## 为什么不只靠 `CLAUDE.md` 或传统 Linter？

| 方案 | 识别 HTTP/CLI 系统边界？ | 跨函数调用图距离？ | 100k+ 长上下文依然稳定？ | 自动改码 + 编译单测回滚门禁？ |
| :--- | :---: | :---: | :---: | :---: |
| **`CLAUDE.md` / Prompt 约束** | 部分 | 无 | 上下文变长后显著退化 | 无 |
| **ESLint / Ruff / Clippy** | 无（单文件/局部语法视角） | 有限 | 是 | 仅报错提示 |
| **Occam (`occam` + `/occam`)** | **支持**（原生 `.scm` 边界查询） | **支持**（双种子 BFS） | **支持**（确定性 Rust 二进制） | **支持**（`L1` + `occam verify`） |

---

## 工作原理

Occam **没有后台常驻进程，也不注入任何自动执行的 Hook**，不会拖慢正常写代码的速度或偷跑 Token，只在你主动调用 `occam` 或 `/occam` 时运行。

```text
  git diff / 指定路径
            │
            ▼
┌──────────────────────────────────────────────────────────┐
│  1. occam analyze (Rust + Tree-sitter, 约 50–200 ms)     │
│     • 自动跳过生成代码 (OpenAPI/Protobuf/Thrift/IDL)     │
│     • 解析 tsconfig extends / references 与静态类型      │
│     • 计算每个函数距外部入口的调用图信任距离             │
└───────────┬──────────────────────────────┬───────────────┘
            │                              │
            ▼                              ▼
   [L1 级：100% 语义等价]          [L2 级：涉及契约或结构拆分]
   • 严格非空参数上的冗余判空/     • 静默吞异常 (`catch { return 0 }`)
     typeof / isinstance           • 可空子字段深层可选链兜底
   • 私有单次调用纯透传包装函数    • Rust `.clone()` 堆砌 / `unsafe`
   • 同文件重复 AST 代码块         • 超长高圈复杂度函数拆分
   • `catch { log; throw err }`            │
   • 复读语法的废话注释                    ▼
            │                     汇总为简洁的 Before -> After
            ▼                     提案，交由开发者确认
   Agent 直接自动执行裁剪
            │
            ▼
┌───────────────────────────┐
│  2. occam verify          │
│     执行编译器与单元测试  │──► 失败？立即回滚该处修改并降级为 L2
└───────────────────────────┘
```

### `L1` 零误删健全性约束

只有静态证据完全闭环时，Occam 才会将问题标为 `L1`：
- **TypeScript**：必须证明 `strictNullChecks: true`（完整穿透 `tsconfig.json` 单基类/TS 5.0 数组 `extends` 继承链与 Project References），且参数非可选、非联合类型、非多态派生泛型（如 `T[K]`、`Awaited<T>`、`NonNullable<T>`），函数体内无形参重赋值或块级同名遮蔽。
- **Python**：自动解包 `Annotated[T, ...]`，严格区分「对 `u: User` 重复检查 `isinstance(u, User)`（冗余 `L1`）」与「对基类 `route: BaseRoute` 检查 `isinstance(route, APIRoute)`（合法多态分发，零误报）」，并保护多 `except` 分支中的异常穿透重抛。
- **Go**：任何能通过编译的 `x == nil` 在 Go 中必然是可为 `nil` 的接口、指针、切片、Map 或函数，因此绝不标为 `L1`；同时完整保留符合 Go 官方规范的 `godoc` 导出注释。
- **`SingleUseWrapper`（单次透传包装）**：要求非导出私有可见性、全仓唯一定义、未剪枝调用次数 `== 1`，且同语言全仓 AST 标识符词法总出现频次严格 `== 2`（1 次声明 + 1 次调用），彻底杜绝误删 JSX 事件属性（`onClick={fn}`）、对象分发表（`{ k: fn }`）、简写属性（`{ fn }`）或 `self._fn` 成员回调。

---

## 快速上手

### 1. 安装 CLI

**方式一：通过 npm / pnpm / bun 安装（推荐，内置 macOS / Linux / Windows 预编译静态二进制，无需安装 Rust）：**

```bash
npm install -g occam-code
# 或使用 pnpm / bun 全局安装：
pnpm add -g occam-code
bun add -g occam-code

# 或免全局安装直接运行：
npx occam-code setup
```

**方式二：通过 Cargo 从源码编译安装（需 Rust `1.85+`）：**

```bash
cargo install --git https://github.com/Chao-superw/occam --locked
```

### 2. 一键接入你的 Coding Agent

```bash
# 全局安装：自动探测本机已安装的 Claude Code、Cursor、Codex、Pi、OpenCode、Antigravity
occam setup

# 或仅安装到当前项目目录（写入 .agents/skills 及已存在的项目级 Agent 配置目录）
occam setup --project .
```

> `occam setup` **不安装任何后台 Hook**，并会对受管文件写入 FNV-1a 内容哈希签名——如果你手动改过技能文件，后续升级绝不会覆盖你的修改（除非显式加 `--force`）。随时可通过 `occam setup --uninstall` 干净卸载。

**（可选）挂载原生 stdio MCP 服务**，让 Agent 直接通过结构化工具调用 `occam_analyze` 与 `occam_verify`：

```bash
# Pi Agent
pi mcp add occam --exposure direct -- occam mcp

# Claude Code
claude mcp add occam -- occam mcp
```

### 3. 开始裁剪

在 Agent 写完一轮需求或准备提 PR 前，直接输入：

```text
/occam
```

也可以在终端里直接单独运行 CLI：

```bash
# 扫描当前未提交的 Git 变更（保留全仓调用图上下文，仅报变更行上的问题）
occam analyze --diff

# 扫描指定目录或文件
occam analyze src/

# 运行自动探测的项目编译与单测门禁（支持 Cargo、tsc、npm/pnpm/yarn/bun、pytest/mypy/pyright、go test、Maven/Gradle）
occam verify
```

---

## 真实仓库评测

### 1. 五大成熟开源项目零误删基准测试

在 Apple Silicon 笔记本上对 `198,385` 行真实生产代码执行全量扫描，**总耗时仅 `462 ms`**：

| 开源仓库 | 语言 | 文件数 | 函数数 | 代码行数 | 扫描耗时 | `L1` 守卫 / 包装函数 / 异常误删数 |
| :--- | :---: | ---: | ---: | ---: | ---: | :---: |
| [`honojs/hono`](https://github.com/honojs/hono) (`src/`) | TypeScript | 268 | 1,858 | 85,558 | `182 ms` | **0** |
| [`BurntSushi/ripgrep`](https://github.com/BurntSushi/ripgrep) (`crates/`) | Rust | 91 | 2,969 | 51,905 | `99 ms` | **0** |
| [`fastapi/fastapi`](https://github.com/fastapi/fastapi) (`fastapi/`) | Python | 54 | 462 | 23,948 | `76 ms` | **0** |
| [`google/gson`](https://github.com/google/gson) (`gson/src/main/java`) | Java | 87 | 993 | 20,209 | `44 ms` | **0** |
| [`spf13/cobra`](https://github.com/spf13/cobra) (`.`) | Go | 36 | 595 | 16,765 | `62 ms` | **0** |

### 2. 野生 AI-Native 开源项目端到端 `/occam` 修复实测

直接从 GitHub 拉取由 Claude Code / AI Agent 原生构建的真实项目，在不注入任何人工代码的前提下，由本地 `pi` Agent 执行 `/occam` 并跑通上游原生测试集：

| AI-Native 仓库 | 语言 | 裁剪目标模块 | 代码行净变化 | 上游原生测试集验收结果 |
| :--- | :---: | :--- | :---: | :--- |
| [`stabgan/openrouter-mcp-multimodal`](https://github.com/stabgan/openrouter-mcp-multimodal) | TypeScript | `src/io/sandbox.ts`, `src/io/media.ts` | `-31 / +26` (**`-5`**) | `15/15` 属性模糊与 SSRF 测试（**3,292 次断言**）全绿 |
| [`THU-Team-Eureka/EurekAgent`](https://github.com/THU-Team-Eureka/EurekAgent) | Python | `src/pipeline.py`, `src/runtime.py` | `-179 / +113` (**`-66`**) | `py_compile` + `5/5` 异步事件队列行为断言全绿 |
| [`adamtwiss/coda`](https://github.com/adamtwiss/coda) | Rust | `src/attacks.rs`, `src/book.rs` | `-166 / +86` (**`-80`**, `-9.7%`) | `300/300` 国际象棋引擎 `cargo test` + `--release` 零警告通过 |

---

## 多语言覆盖范围

<details>
<summary><strong>TypeScript / JavaScript</strong> — 冗余 <code>typeof</code> 与判空、<code>as any</code> / <code>!</code> 类型逃逸、单次透传包装、深层可选链兜底</summary>

- **L1**：严格非空参数上的 `typeof x !== 'string'` 与 `x === null || x === undefined`；新增私有单次透传函数；同文件重复 AST 块；`as any` / `as unknown as` / `@ts-ignore` 逃逸；`catch (e) { console.error(e); throw e }`；复读语法注释。
- **L2**：静默返回 `null` / `[]` 的 `catch` 块；可空子属性判空（`order.coupon === null`）；`a?.b?.c ?? ''` 深层兜底链；高圈复杂度臃肿函数。
</details>

<details>
<summary><strong>Python</strong> — 同类型重复 <code>isinstance</code>、强类型参数 <code>is None</code>、复制粘贴恢复块、宽泛 <code>except Exception</code></summary>

- **L1**：非 Optional 具体类型参数上的 `if x is None:` 与同类型 `isinstance(x, SameType)`；私有单次透传 `_wrapper`；重复 AST 代码块；无错误码的裸 `# type: ignore`；`except Exception as e: logger.error(...); raise`。
- **L2**：`except Exception: return None / pass` 静默吞异常；字面量属性反射兜底 `getattr(obj, "field", default)`；超长函数。
</details>

<details>
<summary><strong>Go</strong> — <code>if err != nil { return nil }</code> 吞错、丢弃错误返回值（<code>v, _ := strconv.Atoi</code>）、单实现接口套娃</summary>

- **L1**：包内私有单次透传函数；同文件重复 AST 块；`.(interface{})` / `.(any)` 空接口强转；非 `godoc` 废话注释。
- **L2**：`if err != nil { log.Println(err); return nil }` 静默吞错；`v, _ := strconv.Atoi(...)` 忽略 `error`（标准 Map/类型断言 comma-ok 写法 `v, _ := m.Get(k)` 自动豁免）；`nil` 判空与臃肿函数。
</details>

<details>
<summary><strong>Rust</strong> — 宽泛 <code>#[allow(...)]</code>、重复循环块、<code>.clone()</code> 堆砌、<code>let _ =</code> 或 <code>.unwrap_or_default()</code> 掩盖 <code>Result</code></summary>

- **L1**：私有单次透传函数；同文件重复 AST 块；`#[allow(dead_code / unused)]` 抑制属性；复读语法注释。
- **L2**：为绕过借用检查器堆砌的 `.clone()`；吞掉 `Result::Err` 的 `.unwrap_or_default()` / `.unwrap_or_else(|_| ...)`（标准 `Option` 链如 `.get()`、`.take()`、`.first()` 自动豁免）；`let _ = fallible_call()`；非测试代码中的 `unsafe` 与 `.unwrap()`。
</details>

<details>
<summary><strong>Java</strong> — <code>@NonNull</code> 冗余判空、<code>@SuppressWarnings("unchecked")</code>、宽泛 <code>catch (Exception)</code> 空集合兜底</summary>

- **L1**：基本类型或 `@NonNull`/`@NotNull` 参数判空；`private` 单次透传方法；`@SuppressWarnings({"unchecked", "rawtypes"})`；`catch (Exception e) { log.error(...); throw e; }`；同文件重复 AST 块。
- **L2**：宽泛 `catch (Exception | Throwable)` 返回空集合或 `null`；未标注非空注解的引用判空；超长高复杂度方法。
</details>

---

## 命令行参考

| 命令 | 说明 |
| :--- | :--- |
| `occam analyze [PATHS...]` | 扫描指定文件或目录（默认 `--root .`），自动遵循 `.gitignore`、`.occamignore` 并跳过生成代码 |
| `occam analyze --diff [--base <REV>]` | 构建全仓调用图，但仅输出当前 Git 变更行中命中的问题 |
| `occam analyze --tier l1 --json` | 按等级（`l1` 或 `l2`）过滤并输出确定性编号（`OCC-001..OCC-NNN`）JSON 证据 |
| `occam analyze --exclude "<GLOB>"` | 排除匹配的文件或目录（可多次传入，对目录遍历与显式单文件目标一致生效） |
| `occam verify [--timeout-secs <N>]` | 在独立进程组中运行自动探测的编译与单测门禁（可通过 `--cmd` 自定义校验命令） |
| `occam setup [--project <DIR>]` | 将 `/occam` 与 `SKILL.md` 安装到已探测的 Coding Agent（支持 `--dry-run`、`--force`、`--uninstall`） |
| `occam mcp` | 启动零网络依赖的 `stdio` JSON-RPC 2.0 MCP 服务（暴露 `occam_analyze`、`occam_verify`） |

---

## 开源协议

[MIT](./LICENSE)
