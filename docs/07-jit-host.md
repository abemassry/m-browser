# The JIT host (src/qemu_jit.rs)

**What this covers.** How m-browser turns the guest code QEMU translates
into machine code: the `env.wasi_jit_*` functions QEMU calls, the module
cache and background compiler behind them, how compiled code is handed
back to QEMU, and how host functions read QEMU's memory. Read it before
changing `src/qemu_jit.rs`, when tuning JIT performance, or when compiled
guest code misbehaves. QEMU's half of the JIT is described in the qemu-wasi
repository's docs/07-tcg-backend.md.

## Overview

QEMU cannot compile WebAssembly itself (WASI has no API for it), so it
hands each hot piece of translated guest code, already a small wasm
module, to the host. m-browser compiles it with Cranelift (wasmtime's
compiler), instantiates it in QEMU's Store (wasmtime's container for
running code) with QEMU's own memory and function table as imports, puts
its entry function into QEMU's function table, and returns the index. QEMU
then calls the code like any C function pointer.

```text
QEMU (tcg/wasm32.c)                      m-browser: jit_load (src/qemu_jit.rs)
TB = wasm module bytes in QEMU's memory
 cold: interpreted, run count + 1
 warm (QEMU_JIT_WARM runs):
   wasi_jit_load_cached(bytes) ------->  1. same bytes instantiated in this
 hot (from QEMU_JIT_HOT runs, every         Store (by_key)? -> its handle
      16 runs until it has a handle):    2. module compiled (JitCache)?
   wasi_jit_load_async(bytes) -------->     if not: CachedOnly -> 0
 QEMU_JIT_ASYNC=0, or not interpretable:            Async -> 0, compile
   wasi_jit_compile(bytes) ----------->               on a qemu-jit thread
                                                    Compile -> compile now
                                         3. Instance::new(module,
                                              [QEMU memory, QEMU table])
 handle <------------------------------  4. table.grow(1, start) = handle
 call_indirect handle(&ctx): runs the machine code Cranelift made
```

## Words used in this document

| Term | Meaning |
|---|---|
| guest, host, vCPU | The emulated x86-64 PC, the real machine (here: m-browser), and one of the guest's virtual CPUs |
| TCG, TB | QEMU's "Tiny Code Generator" translates guest instructions in short runs called translation blocks (TBs). The wasm32 backend emits each TB as a wasm module with one function, `start` |
| JIT | Just-in-time compilation: making machine code while the program runs |
| interpreter tier | QEMU's interpreter for TB modules (`tcg/wasm32/wasi-interp.c.inc` in qemu-wasi's patched `qemu-src/`), used until a TB is hot. Compiling costs about 1 ms per TB, too much for code that runs a few times |
| Cranelift, Module, Instance, Store | wasmtime's compiler; a compiled program; a running copy of it; the container of instances, freed only as a whole ([06-qemu-runner.md](06-qemu-runner.md)) |
| function table, call_indirect | The array C function pointers index into, and the wasm instruction that calls through it |
| handle | What the `wasi_jit_*` loads return: the index of the TB's `start` function in QEMU's function table. 0 means "none" |
| helper | A C function in QEMU that TB code calls for complex work (and that may `longjmp` out) |
| memory mapping | A region of the process's address space; each compiled module holds about two, and Linux caps their number |

## QEMU's side, briefly

1. TCG translates guest code into a TB; the wasm32 backend writes it as a
   module into QEMU's code buffer: one function `start(ctx) -> i32`, two
   imports, `env.buffer` (QEMU's memory) and `env.table` (QEMU's function
   table), and helpers called with `call_indirect` through that table.
2. `tcg_qemu_tb_exec` runs TBs. A TB without a handle for this vCPU is
   interpreted and its run count grows.
3. At `QEMU_JIT_WARM` runs (default 50) QEMU asks `wasi_jit_load_cached`:
   is this module still compiled (from before a TB buffer flush, say)?
4. From `QEMU_JIT_HOT` runs (default 5000) it asks `wasi_jit_load_async`
   every 16 runs (`JIT_ASYNC_RETRY`) until it gets a handle, interpreting
   meanwhile. With `QEMU_JIT_ASYNC=0` or `QEMU_JIT_HOT=0`, and for TBs the
   interpreter cannot run, it calls `wasi_jit_compile` and waits.
5. `compile_and_cache_tb` copies the module's parts into one buffer, makes
   the call, and records the handle in the TB (one slot per vCPU) and in a
   per-thread list, so that all can be forgotten at once.
6. With a handle, QEMU calls the TB through its function table: a plain
   wasm-to-wasm call. A helper that `longjmp`s (`cpu_loop_exit`, for a
   guest exception) throws a wasm exception that unwinds through the TB
   straight to `cpu_exec`'s `setjmp`, because no host frame is in between.

`start(ctx)` gets a pointer to QEMU's per-thread `wasmContext` (CPU state,
stack, current TB) and sets `ctx->tb_ptr` to the next TB to run, or to 0 to
return to QEMU's CPU loop.

## The imports

| Import | Used by current QEMU builds | Behaviour |
|---|---|---|
| `wasi_jit_compile(wasm, len, helpers, n)` | yes | `jit_load(Compile)`: compile now if needed; handle, or 0 on failure |
| `wasi_jit_load_cached(...)` | yes | `jit_load(CachedOnly)`: 0 unless the module is compiled already |
| `wasi_jit_load_async(...)` | yes | `jit_load(Async)`: 0 while it compiles in the background; `JIT_LOAD_FAILED` (`u32::MAX`) once compiling failed |
| `wasi_jit_call(handle, ctx)` | no, legacy | Run a TB from the host; on a trap, log it once per handle, clear `ctx->tb_ptr` (offset 8) so QEMU's loop stops, return 0 |
| `wasi_jit_drop(handle)` | no (declared in tcg/wasi_jit.h, never called) | Nothing, except a log line for unknown handles |
| `wasi_jit_take_pending_exception()` | no, legacy | Return 1 and clear `pending_exception` if it was set |

`wasm`/`len` locate the module's bytes in QEMU's memory; `helpers`/`n` are
an array of n `u32` function table indices of the helpers it calls, used
only for legacy modules. Unused definitions cost nothing, so the legacy
ones stay for older QEMU builds. Exact signatures:
[reference/host-imports.md](reference/host-imports.md).

## jit_load, step by step

1. Start the profiler's timer (`HostWork::JitTotal`); fetch `guest_memory`
   (log `guest memory not set` and return 0 if missing).
2. Look the bytes up in `by_key` while they are still in QEMU's memory.
   Found: an instance of this very module is in this Store, so count
   `stats_shared` and return its handle. This is the fast path: no copy,
   no lock.
3. Otherwise copy the bytes into an `Arc<[u8]>` (out of bounds: log, 0).
4. Lock the shared `JitCache`, and `collect_background()`: move finished
   background compiles into the module cache, rejected ones into `failed`.
5. Get the TB's code, a `TbCode` (its batch and export), according to
   the `LoadMode` (next section), or return.
6. Unlock. Find QEMU's function table (`guest_table`, else the caller's
   `__indirect_function_table` export).
7. The batch's instance in this Store (`batch_instances`), or a new one
   (`instantiate_batch()`): directly with `[memory, table]` if the module
   imports only `env.buffer` and `env.table`, else through
   `legacy_linker`; `instances_in_store += 1`.
8. Get the TB's export, `t<k>` or `start`, with type `(i32) -> (i32)`.
9. `guest_table.grow(1, start)`: the new slot's index is the handle.
10. Record it: `modules[handle]`, `by_key[bytes] = handle`. Return the
    handle.

Any failure in steps 6 to 9 is logged (`[qemu-jit] compile: ...`) and
returns 0.

**Pitfall:** in `Async` mode a 0 means "not ready", so QEMU asks again 16
runs later. A failure to instantiate (for example at the Store's instance
limit) therefore repeats, with a log line each time; only compile failures
become `JIT_LOAD_FAILED`.

## LoadMode

| Mode | Import | Module compiled already | Not compiled yet |
|---|---|---|---|
| `Compile` | `wasi_jit_compile` | Instantiate | Compile now on QEMU's thread (`get_or_compile`), cache, instantiate. On error, save the bytes to `$TMPDIR/qemu-jit-failed.wasm` (default `/tmp`), log, return 0 |
| `CachedOnly` | `wasi_jit_load_cached` | Instantiate | Return 0 |
| `Async` | `wasi_jit_load_async` | Instantiate | `JIT_LOAD_FAILED` if in `failed`; otherwise queue it (`compile_in_background`, unless pending) and return 0 |

Every hit in the module cache counts in `stats_cache_hits`.

## JitCache: compiled modules, shared by all Stores

A `Module` belongs to the Engine, not to a Store, so one compiled TB can be
instantiated in any Store: after a store migration, in the next Store; in
the multi-threaded build, in every vCPU's Store. `JitCache` (one per QEMU
run, behind `Arc<Mutex<...>>`) holds them:

| Field | Purpose |
|---|---|
| `engine` | For compiling |
| `module_cache`, `module_cache_order` | Each TB's `TbCode` (batch and export) keyed by its wasm bytes, and their insertion order: a FIFO (a hit does not refresh an entry) |
| `compiler` | The `BackgroundCompiler`, started on the first `Async` miss |
| `stats_compiled`, `stats_compile_time`, `stats_by_size` | Synchronous compiles: count, time, and count/time/bytes by module size (<512 B, <1 KiB, <2 KiB, <4 KiB, larger) |
| `stats_cache_hits` | Loads served by the module cache |

`cache_module` drops the oldest entry once `MODULE_CACHE_MAX` (18,000)
TBs are cached. The bound exists because every live module holds about two
memory mappings, which count against `vm.max_map_count` together with the
modules still used by a Store (see [06-qemu-runner.md](06-qemu-runner.md));
a batch's module lives while any of its TBs is cached or instantiated. `shrink_module_cache(keep)` drops
the oldest down to `keep`; the runner halves the cache when mappings stay
high after a move. An evicted module stays mapped as long as an instance
in some Store uses it.

Keys are the module bytes (`BytesMap`, a `HashMap<Arc<[u8]>, _>` with
FxHash from the rustc-hash crate). Keys are 1 to 4 KB and hashed on every
load, shared ones included; FxHash is several times faster than Rust's
default SipHash there, and resistance to crafted keys does not matter (QEMU
makes them).

## BackgroundCompiler

```text
QEMU's thread (jit_load, Async miss)       qemu-jit-0 .. qemu-jit-N-1
  compile_in_background(bytes)
    pending += bytes ---- jobs channel ----> Module::new(bytes) (Cranelift)
                                                  |
  next jit_load: collect_background() <-- done ---+  (bytes, Some/None)
    Some: module cache, pending -= bytes
    None: failed += bytes, pending -= bytes
```

- Threads: `QEMU_JIT_THREADS`, else a quarter of the host's CPUs, clamped
  to 1..4 (at least 1 either way). Log:
  `[qemu-jit] compiling TBs in the background on N threads, in batches of
  up to 64`. Each thread compiles a batch at a time
  ([below](#batches-many-tbs-in-one-module-srcqemu_jit_mergers)).
- `jobs`: an unbounded channel of module bytes. The workers share its
  receiver behind a mutex, held only while waiting for the next job.
- `done`: finished compiles, collected by QEMU's thread(s) during
  `jit_load`, under the cache lock. A finished module waits there until
  the next load request, which QEMU makes at most 16 TB runs later.
- `pending`: queued or compiling, so nothing is queued twice. `failed`:
  modules Cranelift rejected (log: `background compile failed`); QEMU
  keeps interpreting those TBs.
- `compiled`, `compile_ns`: atomic counters for the statistics.

Workers exit when the `JitCache`, which owns the channel's sender, is
dropped. Compiling in the background made QEMU about 7% faster and removed
the ~1 ms stalls of QEMU's thread at each compile. `QEMU_JIT_ASYNC=0`
(read by QEMU) turns it off.

## The disk cache: compiled TBs across sessions (src/qemu_jit_disk.rs)

A resumed QEMU, a web tab say, starts with an empty module cache. Every TB
of the guest's programs is interpreted again until it has run 5000 times,
then compiled again, although the guest code, and so the TB's wasm bytes,
are the same as in the last session. `DiskCache` keeps Cranelift's output
on disk, keyed by those bytes, so the next QEMU that meets a TB loads its
machine code in microseconds, at the first `wasi_jit_load_cached` query
(after `QEMU_JIT_WARM`, 50 runs) instead of after 5000 interpreted runs
and a compile.

```text
~/.cache/m-browser/tb-<engine hash>.pack          (-speed.pack: QEMU_JIT_OPT)
  "MBTBPACK" version u32 (2)
  record*: "TBB2" | TB count n u32 | merged u8, 3 zero bytes | code length u32
           | n x (key hash u64, key length u32) | the n keys (TBs' wasm bytes)
           | code (one serialized Module) | CRC32
```

A record is one compiled batch ([next section](#batches-many-tbs-in-one-module-srcqemu_jit_mergers)):
TB k of a merged record is the module's export `t<k>`; an unmerged record
holds one TB, exported as `start`.

| Step | What happens |
|---|---|
| First use in the process | `DiskCache::shared()` opens the pack and reads only the record headers: an index from each key's hash to its record and position. A torn record at the end (m-browser killed while writing) is cut off; a pack of another version is started afresh |
| Miss in the module cache | `JitCache::load_from_disk()`: read the record, check the CRC and that the stored key is exactly the TB's bytes (a hash collision cannot run the wrong code), `Module::deserialize`, and put every TB of the batch in the module cache: a resumed guest is likely to need the others soon |
| Compile | `TbCompiler::compile_batch()` appends each new batch (`store_batch()`), until the pack reaches `QEMU_JIT_DISK_CACHE_MB` |

Why it is safe to load machine code from a file: the file name carries
the engine's `precompile_compatibility_hash()`, so another wasmtime version
or other engine settings use another pack, and wasmtime checks again on
`deserialize`. The file is written only by m-browser, in the user's own
cache directory.

Measured on the web checkpoint (four pages opened by typing their address,
seconds from typing to the page drawn, average over the four):

| Run | Average |
|---|---|
| Before the disk cache | 49.8 s |
| First run with it (filling the pack, 5,400 TBs, 76 MiB) | 54.1 s |
| Later runs (5,800 TBs loaded at about 50 us each) | 37.1 s, 40.7 s |

Single pages vary by 5 s or more from run to run (other programs on the
host), so compare averages over several pages and runs.

**Pitfall:** the first version stored one module per TB. Every TB a
earlier session had compiled was then loaded at its 50th run, so many
more modules were alive at once than before; past about 22,000 the
process exceeded the 45,000 memory mappings at which vCPUs move to fresh
Stores (`MAP_COUNT_SOFT_LIMIT`), 59 to 128 moves per run, and pages took
85-91 s instead of 37. Batches are what keep the number of modules down.

**Note:** the disk cache helps the CachedOnly query only because the host
answers it from disk: QEMU's code is unchanged, and so is every saved
state.

### Optimized TBs: QEMU_JIT_OPT=speed

QEMU's engine compiles TBs with `OptLevel::None`, because compile time
mattered most when every session compiled everything again. With
`QEMU_JIT_OPT=speed`, `TbCompiler` compiles TBs with a second engine with
the same settings and `OptLevel::Speed`, and loads the result into QEMU's
engine, as `load_qemu_module()` does for QEMU itself. Compiles are slower,
but they run on the background threads, and with the disk cache each TB is
compiled once for all later sessions. Optimized code goes into its own
pack (`-speed.pack`), because the compatibility hash ignores the
optimization level.

Measured the same way, later runs averaged 37.4 s: no gain that stands out
from the noise, which says that the quality of the TBs' machine code is not
what limits a page load. It stays off by default, as an experiment.

## Batches: many TBs in one module (src/qemu_jit_merge.rs)

Every wasmtime `Module` maps its machine code with mappings of its own,
about two, and Linux allows a process 65,530 (`vm.max_map_count`). The
runner moves QEMU to fresh Stores above 45,000, which throws away every TB
instance ([06-qemu-runner.md](06-qemu-runner.md)). So the number of
compiled modules alive at once, not compile time, limits how much guest
code can run compiled. The answer is to compile TBs together:

```text
qemu-jit-N thread                          JitCache
  jobs.recv(): first TB                      module_cache: TB bytes -> TbCode
  more for QEMU_JIT_BATCH_MS (10 ms),          TbCode = (Arc<TbBatch>, Some(k) | None)
    at most BATCH_MAX (64)                   QemuJitState (per Store)
  merge() -> one module, exports t0..tN-1      batch_instances: TbBatch id -> Instance
  Module::new (one compile)                  jit_load: instance of the batch (made on
  disk.store_batch(all N keys, code)           first use), export t<k>, table slot
  done += N x (key, TbCode)
```

`merge()` copies each TB's types one after the other, so TB k's type i
becomes `base_k + i`, and renumbers the only module-relative immediates a
TB body has: the type indices of `call_indirect` (helper calls) and
`return_call_indirect`. To find them it walks every instruction; it knows
the subset QEMU's backend emits (the one its interpreter accepts) and a
few more. On anything else (other sections, imports that differ, an
unknown opcode) it returns `None`, and the TBs are compiled one by one.
If a merged module fails to compile, `compile_batch()` compiles its TBs
one by one too, so one bad TB cannot fail the others.

Measured on 2,000 real TBs (taken from a pack): merged in batches of 64,
compiling took 95 us per TB, against 690 us one by one. The fixed cost of
a module dominates for code this small.

| Item | Purpose |
|---|---|
| `TbBatch` | A compiled module and an id, shared (`Arc`) by its TBs' `TbCode`s |
| `TbCode` | A TB's batch and export: `t<k>` (merged) or `start` |
| `batch_instances` | One instance per batch per Store; `instances_in_store` counts these |
| `background_batches()` | Modules made by background compiles, in the JIT statistics |

## QemuJitState: instances in one Store

| Field | Purpose |
|---|---|
| `cache` | The shared `JitCache` |
| `modules` | Handle to `CompiledTB { instance, start_func }`, for the legacy `wasi_jit_call` and the check in `wasi_jit_drop` |
| `by_key` | Module bytes to handle, for this Store |
| `batch_instances` | The instance of each batch (`TbBatch` id) in this Store |
| `instances_in_store` | Batch instances created in this Store; the runner moves to a fresh Store when it is high |
| `stats_shared` | Loads served by `by_key` |

**Why identical TBs can share one instance and one table slot.** A TB
module has no state of its own: TCG's registers are locals of its function,
and its memory and table are QEMU's. Its code is also position independent:
addresses near the TB are computed from `ctx->tb_ptr` instead of being
constants. So any TB with the same bytes behaves the same, whatever
address it was translated at. After a TB buffer flush, retranslated code
gets its old handle back (at its `QEMU_JIT_WARM`-th run) for a hash
lookup, and instances, which only a Store migration frees, pile up far
more slowly.

That is also why `wasi_jit_drop` frees nothing: other TBs may use the same
handle, and a slot cannot be reused while any TB in QEMU might still hold
its index. `reset_for_new_store()` clears `modules`, `by_key`,
`batch_instances` and `instances_in_store` when the runner moves QEMU to a
fresh Store.

## Instantiation without a Linker, and legacy_linker

Current TB modules import exactly `env.buffer` and `env.table`. `jit_load`
then builds the import list itself (`GuestMem::to_extern()` and the table,
in the module's import order) and calls `Instance::new`: building a Linker
for each of thousands of TBs would cost far more.

Modules from older QEMU builds import each helper as `helper.N`.
`legacy_linker` builds a Linker per module with `env.buffer`, `env.table`
and, for each helper, a host trampoline (`Func::new`) that looks up
`helpers[N]` in QEMU's table and calls it; `read_helper_indices` reads the
array. A wasm exception cannot cross the trampoline's host frame, so it
sets `pending_exception` and fails; QEMU then called
`wasi_jit_take_pending_exception` and re-raised `cpu_loop_exit` in C. Every
helper call, and every TB call (`wasi_jit_call`), went through the host:
the current design avoids all of it.

## Table slots and handles

- `guest_table.grow(1, start)` appends one slot and returns the old size,
  which is the new slot's index and the handle. It is never 0: QEMU's
  table starts with its own entries (about 8,900). QEMU is linked with
  `--export-table --growable-table` (qemu-wasi's scripts/fix_build_ninja.py)
  so that the host can do this.
- Slots are never freed or reused within a Store: the table grows by one
  per distinct module. A new Store starts from QEMU's own entries again.
- A handle is valid only in the Store, and table, that made it. After a
  move, every handle is stale (`wasi_qemu_jit_reset`). In the
  multi-threaded build each vCPU has its own Store and table, and QEMU
  keeps one handle per vCPU in each TB (8 slots: at most 8 vCPUs).

## Reading QEMU's memory: GuestMem, with_guest, with_guest_mut

`QemuHostState::guest_memory` is a `GuestMem`: `Plain(Memory)`, QEMU's own
memory, or `Shared(SharedMemory)` in the multi-threaded build. Host
functions access it with:

```rust
with_guest(&caller, ptr, len, |bytes: &[u8]| ...)              // -> Option<R>
with_guest_mut(&mut caller, ptr, len, |bytes: &mut [u8]| ...)  // -> Option<R>
```

`None` means the range is outside the memory. They take closures because
a plain memory's bytes are borrowed from the Store, while a shared
memory's bytes belong to no Store; a closure works for both and keeps the
borrow short. With shared memory, other threads may write the bytes while
the closure runs: `with_guest` callers must accept an inconsistent snapshot
(a torn frame, say), and `with_guest_mut` relies on QEMU handing the host
buffers no other thread touches meanwhile.

**Pitfall:** copy what you need inside the closure, never keep the slice,
and never call back into wasm from it. Convert QEMU's pointers with
`ptr as u32 as usize`: a negative `i32` would otherwise sign-extend.

## QemuHostState: the data of every QEMU Store

| Field | Purpose |
|---|---|
| `wasi` | `WasiSlot::Own(WasiP1Ctx)` in the single-threaded build; `WasiSlot::Shared(Arc<SharedWasi>)`, one context for all threads, in the other |
| `wasi_locked` | Whether this Store holds the shared context's lock |
| `jit` | `QemuJitState` |
| `gfx` | `Arc<Mutex<QemuGfxState>>`, the display ([09-display-and-input.md](09-display-and-input.md)) |
| `guest_memory`, `guest_table` | QEMU's memory and function table in this Store, set after instantiation |
| `pending_exception` | Legacy helper trampolines only |
| `limits` | `qemu_store_limits()`: up to 150,000 instances per Store instead of wasmtime's 10,000 |

`wasi_ctx()` is how wasmtime-wasi's functions get the WASI context: the
own one, or the shared one after taking its lock, which a call hook
releases when the WASI function returns (`release_wasi()`;
[08-threads.md](08-threads.md)).

## Looking at TB modules

- `QEMU_JIT_DUMP=<dir>[,<n>]` (m-browser): `dump_tb_module` writes every
  n-th newly compiled module (default every 100th) to
  `<dir>/tb-0000100.wasm` and so on. Cache hits are not dumped.
- `QEMU_TB_DUMP=<pc>,<dir>` (QEMU): writes the module of the TB at guest
  address `<pc>` (hex) to `<dir>/tb_<pc>.wasm` when QEMU asks the host to
  load it.
- A module Cranelift rejects in `Compile` mode is saved to
  `$TMPDIR/qemu-jit-failed.wasm`, overwritten each time. Background
  failures are only logged: reproduce with `QEMU_JIT_ASYNC=0`.

**Pitfall:** with background compiling, the modules collected in one
`collect_background()` call usually get the same number, so dumps
overwrite each other and fewer than every n-th are kept. For exact
sampling add `QEMU_JIT_ASYNC=0`.

For example, from the m-browser directory (GUI or headless both work):

```sh
QEMU_JIT_DUMP=/tmp/tbs,500 ./target/release/m-browser
wasm-tools print /tmp/tbs/tb-0000500.wasm | less    # the text format
wasm-tools validate /tmp/tbs/tb-0000500.wasm         # is it valid wasm?
```

What to expect, from the generator (`wasm_finalize_module` in
`tcg/wasm32/tcg-wasm32-helpers.c.inc`, qemu-wasi's `qemu-src/`): type 0 is
`(func (param i32) (result i32))`, then one type per helper; the imports
`env.buffer` (a memory, `shared` in the multi-threaded build) and
`env.table`; one function, exported as `start`, with 2 `i32` and 30 `i64`
locals (temporaries and TCG's registers); a `loop` whose blocks are guarded
by a block-pointer local, and helper calls as `i32.const <table index>`
then `call_indirect`.

## Measurements: page times

Measured with the headless runner on the web checkpoint: four pages
opened by typing their address (seconds from the first key to the page
drawn, averaged), the variants run in turn within each round so that
the load of other programs on the host hits them alike.

| Variant | Round 1 | Round 2 | Flushes | Memory mappings |
|---|---|---|---|---|
| Previous release (256 MiB buffer, one module per TB) | 30.6 s | 28.5 s | 10 | 7,700-8,400 |
| Batches, disk cache, 512 MiB buffer (the default) | 17.1 s | 14.3 s | 2 | about 8,900 |
| ... and `QEMU_JIT_HOT=1000` | 16.3 s | 16.1 s | 2 | 13,000-24,000 |
| ... and `QEMU_JIT_BATCH_MS=50` | 13.9 s | 15.3 s | 2-3 | about 27,000 |

The two flushes left happen while the checkpoint resumes. All variants
share one disk pack, so a variant that compiles more TBs (HOT=1000) also
speeds up the runs after it; round 2 shows the defaults alone at 14.3 s.

Where the time went, before these changes (QEMU_PROFILE, vCPU 0):

| Where | Share |
|---|---|
| Idle, waiting for work (`qemu_wait_io_event`) | about 40% |
| The TCG interpreter (`interp_exec`) | 35% |
| Translating guest code (`tb_gen_code`) | 6% |
| Running TBs and looking them up | about 6% |

So most busy time went to running TBs in the interpreter and translating
them again after flushes. The bigger buffer removes the flushes; the disk
cache makes code compiled in earlier sessions available at a TB's 50th
run instead of its 5,000th.

Tried, and not kept:

| Change | Result |
|---|---|
| `QEMU_JIT_OPT=speed` (Cranelift optimizing TBs) | No gain: TBs are short, and the time is not in their code |
| `QEMU_JIT_HOT=1000` | No clear gain; three times the memory mappings, closer to the Store moves at 45,000 |
| Longer batch window (`QEMU_JIT_BATCH_MS=50`) | Within noise |
| Chaining TBs in QEMU (`return_call_indirect` to the next TB instead of returning to the loop) | 11% slower (36.0 s against 32.3 s); a tail call through a table is dearer than the return and lookup it saves |
| 1024 MiB buffer | Like 512 MiB in this workload; QEMU's resident memory grew from about 2 to 3.6 GB |

**Note:** the 512 MiB buffer costs about 400 MiB more host memory per
web tab than 256 MiB. Set `QEMU_TB_SIZE=256` on hosts short of memory.

## Tuning knobs

| Knob | Read by | Default | Effect |
|---|---|---|---|
| `QEMU_JIT_HOT` | QEMU | 5000 | Interpreted runs before a TB is compiled; 0 compiles every TB at its first run, synchronously |
| `QEMU_JIT_WARM` | QEMU | 50 | Runs before QEMU asks for a module the host still has |
| `QEMU_JIT_ASYNC=0` | QEMU | on | Compile synchronously, on QEMU's thread |
| `QEMU_JIT_THREADS` | m-browser | CPUs / 4, 1..4 | Background compiler threads |
| `QEMU_JIT_BATCH_MS` | m-browser | 10 | How long a compiler thread gathers a batch (up to 64 TBs) |
| `QEMU_JIT_DISK_CACHE=off` | m-browser | on | No compiled TBs on disk |
| `QEMU_JIT_DISK_CACHE_MB` | m-browser | 1024 | Size limit of the pack; new TBs are not stored beyond it |
| `QEMU_JIT_OPT=speed` | m-browser | unoptimized | Compile TBs with `OptLevel::Speed` (own pack) |
| `QEMU_WASM_OPT` | m-browser | unset | `speed`: optimize TBs too; `none`: QEMU unoptimized ([06-qemu-runner.md](06-qemu-runner.md)) |
| `QEMU_MIGRATE_AFTER` | m-browser | 100000 | TB instances per Store before a move |
| `QEMU_JIT_STATS`, `QEMU_JIT_DUMP` | m-browser | off | Statistics every minute; module dumps |
| `MODULE_CACHE_MAX` | constant | 18,000 | Compiled modules kept |
| `-accel tcg,tb-size=<MiB>` | QEMU option | 512 when m-browser starts or resumes QEMU (`QEMU_TB_SIZE`, `qemu_save::DEFAULT_TB_SIZE_MIB`) | Translated-code buffer. Too small: frequent `[qemu-wasi] TB buffer flush` and recompiles |

All variables are listed in
[reference/environment-variables.md](reference/environment-variables.md);
measuring their effect is described in [12-profiling.md](12-profiling.md).

**Pitfall:** keep the start of `jit_load` cheap. QEMU asks again and again
(every 16 runs of a hot TB until it is ready, and again after every flush
or move), so the `by_key` lookup is on a hot path; never hold the
`JitCache` lock while wasm code runs.
