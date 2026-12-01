# Operational Rust-only status

Operational Rust-only means normal use does not require a Node, npm, bun or
pnpm executable. It does not yet mean the implementation is Rust-native, and it
does not yet mean every framework profile satisfies that requirement.

## Current support tiers

| Profile | Compiler execution | External Node required | Status |
|---|---|---:|---|
| Vanilla generated applications | Rust | No | Covered by generated-app and SSR/standalone acceptance |
| React generated applications | Rust/native transform | No for compilation and execution | Covered offline by checked-in pinned package tarballs; state-preserving refresh and synchronous SSR hydration are covered in Chromium |
| Vue 3.5.22 | Official browser compiler embedded in rquickjs | No for the default embedded host | Experimental operational Rust-only profile; explicit Node remains a transitional fallback |
| Svelte 5.39.6 | Official self-contained compiler embedded in rquickjs | No for the default embedded host | Experimental operational Rust-only profile; explicit Node remains a transitional fallback |

`framework.compiler_host = "rust"` is an experimental opt-in only for Vue. It uses the community Rust-native Verter pipeline and currently has reduced external type-analysis parity, so it is not the production default. Ferrite does not maintain an in-repo Svelte compiler: Svelte uses the official self-contained compiler embedded in rquickjs because no mature, correct Rust-native Svelte compiler/library currently exists. The production compiler policy is to reuse maintained official or community implementations—Oxc for JavaScript/TypeScript-oriented transforms, Verter only where Vue parity is proven, and official Vue/Svelte compiler payloads embedded in rquickjs—rather than reimplementing framework compilers.

The SSR embedded runtime remains separate from framework compilation. Vue 3.5.22
and Svelte 5.39.6 use the same embedded runtime technology for their official
compilers by default. The exact validated compiler JavaScript payloads are
compressed into the Ferrite binary with their MIT license texts; acceptance
deletes the corresponding installed compiler files before building, proving the
toolchain does not execute or read a project-side compiler program. Selecting `runtime.backend = "rquickjs"` never by itself
implies that a framework compiler is embedded.

The embedded rquickjs runtime provides the server-rendering web-platform subset
needed by framework runtimes rather than a full browser API surface. In addition
to timers, UTF-8 `TextEncoder`/`TextDecoder` (including streaming decode),
`structuredClone` and the explicit `ReadableStream` subset, `URL` and
`URLSearchParams` are backed by Rust's WHATWG URL parser/form serializer in the
host binary. `crypto.getRandomValues` and `crypto.randomUUID` use operating-system
secure randomness. Unsupported browser APIs still fail explicitly instead of
being silently approximated.

## Inspect contract

`ferrite inspect --json` exposes `compilerHosts` for the selected framework
profile. Each entry reports:

- `framework`: the enabled framework or default `vanilla` pipeline;
- `host`: `native`, `embedded`, `rust`, `node` or `disabled`;
- `execution`: `rust`, `embedded-rquickjs`, `external-node-process` or `unavailable`;
- `externalNodeRequired`: whether normal component compilation requires an
  external Node executable;
- `support`: the current evidence tier.

Human-readable `ferrite inspect` prints the same operational classification.
Use this before claiming a project is operational Rust-only.

## Acceptance profile

```bash
python3 scripts/acceptance.py --profile rust-only
```

The profile intentionally does not require Node. It currently proves the parts
that can execute without it: compiler-host reporting, generated vanilla
applications in real Chromium/Firefox, generated React dev/refresh, client and SSR production builds/previews plus embedded Vue
client and SSR production builds/previews using only checked-in pinned package tarballs,
embedded Svelte dev/HMR and SSR production builds/previews, production module-worker, WASM and URL-asset packaging/execution, framework islands in dev/preview/prerender, compiler-free embedded static/SSR/streaming standalone binaries, streamed prerendering and standalone streaming
recovery. Standalone output is a copy of the Ferrite executable with an appended compressed asset/renderer payload; it boots without project sources, Cargo or a compiler sidecar. The generated tests run
their Ferrite child processes with an empty `PATH`.

The profile is a stronger baseline, not final production proof. Vue and Svelte
are operational Rust-only through embedded official compilers, but those are
embedded JavaScript runtimes rather than Rust-native compilers; type dependency
edge cases and cross-platform release matrices
require continued acceptance before the full production claim is complete. Compiler parity work should prefer maintained upstream/community implementations over in-repo compiler rewrites.

## Relative-base SSR and prerendering

With `base = "./"`, generated SSR shells and preload URLs are depth-aware. A
`src` or `href` value beginning with `./` in an SSR shell is treated as a
deployment-root-relative framework URL: `/products/item` receives `../` asset
prefixes, while a prerendered `/products/item/index.html` receives `../../`
because the materialized file is one directory deeper. Renderer-produced HTML
inside the outlet is not rewritten, so application-controlled relative links
keep their normal document-relative behavior. Dynamic SSR derives depth from
the request path; static generation passes the final output-file depth
explicitly. Absolute bases such as `/` or `/app/` are unchanged.

## Performance smoke budgets

```bash
python3 scripts/acceptance.py --profile performance
```

The performance profile builds the release CLI and runs
`scripts/performance.py` against `scripts/performance-budgets.json`. The
deterministic fixture records first/warm CLI startup, transform latency, build
time, process-cold dev startup, HMR server broadcast/invalidation latency,
browser-application HMR latency in Chromium, streaming SSR throughput/latency
under concurrency, and maximum observed RSS. Reports include CPU, OS, Python and
CLI metadata; they are regression smoke evidence for the measured host, not
cross-platform certification.
