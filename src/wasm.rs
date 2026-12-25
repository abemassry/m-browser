use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::error::Error as StdError;

use anyhow::Context;
// use clap::Parser;
// use wasi_frame_buffer_wasmtime::WasiFrameBufferView;
use wasi_graphics_context_wasmtime::WasiGraphicsContextView;
use wasi_surface_wasmtime::{Surface, SurfaceDesc, WasiSurfaceView};
use wasi_webgpu_wasmtime::{MainThreadSpawner, WasiWebGpuView};
use wasi_webgpu_wasmtime::reexports::{wgpu_core, wgpu_types};

use wasmtime::{
    component::{Component, Linker},
    Config, Engine, Store, UpdateDeadline,
};

use wasmtime_wasi::{ResourceTable, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};
use wasmtime_wasi_io::IoView;

use crate::qemu_jit;
use crate::qemu_gfx;
use crate::saved_state::wasi::ProgramClock;

// #[derive(clap::Parser, Debug)]
// struct RuntimeArgs {
//     /// The example name
//     #[arg(long)]
//     example: String,
// }

// wasmtime::component::bindgen!({
//     path: "../../wit/",
//     world: "example",
//     async: {
//         only_imports: [],
//     },
//     with: {
//         "wasi:graphics-context/graphics-context": wasi_graphics_context_wasmtime::wasi::graphics_context::graphics_context,
//         "wasi:surface/surface": wasi_surface_wasmtime::wasi::surface::surface,
//         // "wasi:frame-buffer/frame-buffer": wasi_frame_buffer_wasmtime::wasi::frame_buffer::frame_buffer,
//         "wasi:webgpu/webgpu": wasi_webgpu_wasmtime::wasi::webgpu::webgpu,
//     },
// });

struct HostState {
    pub table: ResourceTable,
    pub ctx: WasiCtx,
    pub wgpu_instance: Arc<wgpu_core::global::Global>,
    // pub surface_proxy: Option<wasi_surface_wasmtime::SurfaceProxy>,
    // pub main_thread_proxy: wasi_surface_wasmtime::WasiWinitEventLoopProxy,
    pub surface: Arc<Mutex<Option<Surface>>>,
}

impl HostState {
    // fn new(main_thread_proxy: wasi_surface_wasmtime::WasiWinitEventLoopProxy) -> Self {
    fn new(clock: ProgramClock) -> Self {
        Self {
            table: ResourceTable::new(),
            ctx: WasiCtxBuilder::new().inherit_stdio().monotonic_clock(clock).build(),
            wgpu_instance: Arc::new(wgpu_core::global::Global::new(
                "webgpu",
                &wgpu_types::InstanceDescriptor {
                    backends: wgpu_types::Backends::all(),
                    flags: wgpu_types::InstanceFlags::from_build_config(),
                    backend_options: Default::default(),
                    memory_budget_thresholds: Default::default(),
                },
            )),
            // surface_proxy: None,
            surface: Arc::new(Mutex::new(None)),
        }
    }
}

impl IoView for HostState {
    fn table(&mut self) -> &mut ResourceTable {
        &mut self.table
    }
}

impl wasmtime::component::HasData for HostState {
    type Data<'a> = &'a mut HostState;
}

impl WasiView for HostState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.ctx,
            table: &mut self.table,
        }
    }
}



impl WasiGraphicsContextView for HostState {}
// impl WasiFrameBufferView for HostState {}

struct UiThreadSpawner;

impl wasi_webgpu_wasmtime::MainThreadSpawner for UiThreadSpawner {
    async fn spawn<F, T>(&self, f: F) -> T
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        // self.0.spawn(f).await
        println!("spawning");
        f()
    }
}

impl WasiWebGpuView for HostState {
    fn instance(&self) -> Arc<wgpu_core::global::Global> {
        Arc::clone(&self.wgpu_instance)
    }

    fn ui_thread_spawner(&self) -> Box<impl MainThreadSpawner> {
        println!("ui_thread_spawner");
        // todo!()
        Box::new(UiThreadSpawner)
    }
}

impl WasiSurfaceView for HostState {
    fn create_canvas(&self, desc: SurfaceDesc) -> Surface {
        println!("create_canvas");
        // block_on(self.main_thread_proxy.create_window(desc))
        // todo!()
        self.surface.lock().unwrap().take().unwrap()
        // wasi_surface_wasmtime::Surface::new(Box::new(MyWindowWrapper(surface)))
    }
}

// impl ExampleImports for HostState {
//     fn print(&mut self, s: String) {
//         println!("{s}");
//     }
// }


/// Pauses, resumes and stops a wasi-gfx component, from any thread.
///
/// A component runs on a thread of its own, either inside its wasm code or
/// waiting in a host call, usually for its next animation frame. Wasmtime's
/// *epochs* reach into the wasm code: each component has an engine of its
/// own, and incrementing that engine's epoch makes the component's code
/// call `at_epoch` at its next check (wasmtime checks on entering a
/// function and at the end of each loop iteration). There a paused
/// component waits, and a stopped one traps. A component waiting for a
/// frame needs no help: it gets no frames while paused (see
/// `tab_program::ComponentTab`).
///
/// Its monotonic clock is a `ProgramClock`, which stands still while it is
/// paused, so that an animation goes on from where it stopped instead of
/// jumping ahead by the time the tab was in the background.
pub struct ComponentControl {
    engine: Engine,
    clock: ProgramClock,
    state: Mutex<RunState>,
    changed: Condvar,
}

#[derive(Default)]
struct RunState {
    paused: bool,
    stopped: bool,
}

impl ComponentControl {
    /// A control with a new engine for one component.
    pub fn new() -> anyhow::Result<Arc<Self>> {
        let mut config = Config::default();
        config.wasm_component_model(true);
        config.async_support(true);
        config.epoch_interruption(true);
        Ok(Arc::new(ComponentControl {
            engine: Engine::new(&config)?,
            clock: ProgramClock::new(),
            state: Mutex::new(RunState::default()),
            changed: Condvar::new(),
        }))
    }

    /// Pause the component at its next epoch check; its clock stops now.
    pub fn pause(&self) {
        let mut state = self.state.lock().unwrap();
        if state.paused || state.stopped {
            return;
        }
        state.paused = true;
        self.clock.pause();
        drop(state);
        self.engine.increment_epoch();
    }

    pub fn resume(&self) {
        let mut state = self.state.lock().unwrap();
        if !state.paused {
            return;
        }
        state.paused = false;
        self.clock.resume();
        self.changed.notify_all();
    }

    /// Make the component trap at its next epoch check, paused or not.
    pub fn stop(&self) {
        self.state.lock().unwrap().stopped = true;
        self.changed.notify_all();
        self.engine.increment_epoch();
    }

    pub fn is_paused(&self) -> bool {
        self.state.lock().unwrap().paused
    }

    pub fn is_stopped(&self) -> bool {
        self.state.lock().unwrap().stopped
    }

    /// Wasmtime calls this when the component's code reaches its epoch
    /// deadline: wait while paused, then go on until the next increment,
    /// or trap if stopped.
    fn at_epoch(&self) -> UpdateDeadline {
        let mut state = self.state.lock().unwrap();
        while state.paused && !state.stopped {
            state = self.changed.wait(state).unwrap();
        }
        if state.stopped {
            UpdateDeadline::Interrupt
        } else {
            UpdateDeadline::Continue(1)
        }
    }
}

pub struct Wasm {
    engine: Engine,
    linker: Linker<HostState>,
    store: Store<HostState>,
    surface: Arc<Mutex<Option<Surface>>>,
}
impl Wasm {
    /// A runtime for one component, controlled by `control`.
    pub fn new(control: &Arc<ComponentControl>) -> anyhow::Result<Wasm> {
        // env_logger::builder()
        //     .filter_level(log::LevelFilter::Info)
        //     .init();

        // let args = RuntimeArgs::parse();

        let engine = control.engine.clone();
        let mut linker: Linker<HostState> = Linker::new(&engine);

        wasi_webgpu_wasmtime::add_to_linker(&mut linker)?;
        // wasi_frame_buffer_wasmtime::add_to_linker(&mut linker)?;
        wasi_graphics_context_wasmtime::add_to_linker(&mut linker)?;
        wasi_surface_wasmtime::add_only_surface_to_linker(&mut linker)?;
        wasmtime_wasi::p2::add_to_linker_sync(&mut linker)?;

        // fn type_annotate<F>(val: F) -> F
        // where
        //     F: Fn(&mut HostState) -> &mut dyn ExampleImports,
        // {
        //     val
        // }
        // let closure = type_annotate::<_>(|t| t);
        // Example::add_to_linker_imports_get_host(&mut linker, closure)?;

        // let (main_thread_loop, main_thread_proxy) =
        //     wasi_surface_wasmtime::create_wasi_winit_event_loop();
        // wasi_surface_wasmtime:
        let host_state = HostState::new(control.clock.clone());
        let surface = Arc::clone(&host_state.surface);

        let mut store = Store::new(&engine, host_state);
        // The first increment of the epoch (a pause or a stop) reaches the
        // deadline; at_epoch then sets the next one.
        store.set_epoch_deadline(1);
        let at = Arc::clone(control);
        store.epoch_deadline_callback(move |_| Ok(at.at_epoch()));

        Ok(Wasm {
            engine,
            linker,
            store,
            surface,
        })
    }

    /// Run the component's `run` export, drawing into `surface`, until it
    /// returns or fails. A stopped component fails with a trap (see
    /// `ComponentControl::stop`).
    pub async fn run_wasm(&mut self, wasm_path: &str, surface: Surface) -> anyhow::Result<()> {
        self.surface
            .lock()
            .map_err(|_| anyhow::anyhow!("the surface's lock is poisoned"))?
            .replace(surface);

        let component = Component::from_file(&self.engine, wasm_path)
            .with_context(|| format!("cannot load the component {wasm_path}"))?;
        let instance =
            wasmtime_wasi::p2::bindings::Command::instantiate_async(&mut self.store, &component, &self.linker)
                .await
                .context("cannot instantiate the component")?;
        match instance.wasi_cli_run().call_run(&mut self.store).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(())) => anyhow::bail!("the component's run function returned an error"),
            Err(e) => Err(e),
        }
    }
}

// ---------------------------------------------------------------------------
//  Core module execution path for QEMU (WASIp1 + JIT)
// ---------------------------------------------------------------------------

/// Run a core WebAssembly module (not a Component) with WASIp1 support and
/// the QEMU JIT host extension.
///
/// This is used for the QEMU wasm binary which is a plain core module that
/// imports `wasi_snapshot_preview1` functions (WASIp1) plus three custom
/// `env::wasi_jit_*` functions.
///
/// `wasm_path`  — path to the .wasm file (e.g. "qemu-system-x86_64")
/// `qemu_args`  — command-line arguments to pass to the guest
///                (e.g. ["-drive", "file=/disk.qcow2,format=qcow2", "-m", "512"])
/// `preopen_dirs` — list of (host_path, guest_path) pairs to pre-open
///                  (e.g. [("/home/user/vm", "/")] so the guest can access disk images)
/// `surface`    — optional wasi_surface for display output (None = headless / -nographic)
/// `event_queue` — shared event queue for injecting input events from the main thread
/// `stop`       — when set, QEMU quits cleanly and this returns (QEMU reactor builds)
/// `saving`     — lets QEMU be paused, saved and resumed (qemu_save.rs; reactor builds)
pub fn run_wasm_module(
    wasm_path: &str,
    qemu_args: &[&str],
    preopen_dirs: &[(&str, &str)],
    surface: Option<wasi_surface_wasmtime::Surface>,
    event_queue: qemu_gfx::GfxEventQueue,
    stop: Option<Arc<AtomicBool>>,
    saving: Option<crate::qemu_save::Saving>,
) -> anyhow::Result<()> {
    use qemu_jit::{QemuHostState, QemuJitState};
    use std::time::Instant;

    let t0 = Instant::now();

    // Engine — sync (no async_support), no component model needed
    // Enable standard wasm exception handling needed by QEMU's setjmp/longjmp
    // emulation (compiled with -mllvm -wasm-enable-sjlj -mllvm --wasm-use-legacy-eh=false
    // which emits try_table instructions using the standard exceptions proposal).
    let mut config = Config::default();
    config.wasm_exceptions(true);
    // Enable detailed backtraces with DWARF debug info (QEMU is compiled with -g)
    // This gives us function names and source locations in error traces.
    config.wasm_backtrace_details(wasmtime::WasmBacktraceDetails::Enable);
    // Note: legacy_exceptions is NOT needed — QEMU binary uses standard
    // exception handling (try_table) compiled with --wasm-use-legacy-eh=false.
    //
    // Performance: TBs are compiled at runtime by Cranelift. The default opt
    // level (Speed) is very slow for our many small per-TB modules. Use
    // `None` to dramatically reduce per-TB compile latency. The QEMU module
    // itself only compiles once at startup so this trade-off is fine.
    config.cranelift_opt_level(wasmtime::OptLevel::None);
    // Experiment: QEMU_WASM_OPT=speed compiles everything optimized.
    if std::env::var("QEMU_WASM_OPT").as_deref() == Ok("speed") {
        config.cranelift_opt_level(wasmtime::OptLevel::Speed);
    }
    // QEMU_PROFILE=1: sample where QEMU spends its time (see qemu_profile.rs).
    let profiling = crate::qemu_profile::configure(&mut config);
    // The multi-threaded QEMU (see qemu_threads.rs) shares its memory
    // between its threads.
    config.shared_memory(true);
    let engine = Engine::new(&config)?;
    println!("[qemu] [{:>7.3}s] Engine created", t0.elapsed().as_secs_f64());

    // Load the core module
    println!("[qemu] [{:>7.3}s] Loading module from: {wasm_path}", t0.elapsed().as_secs_f64());
    let module = match load_qemu_module(&engine, &config, wasm_path) {
        Ok(m) => {
            println!("[qemu] [{:>7.3}s] Module loaded successfully", t0.elapsed().as_secs_f64());
            m
        }
        Err(e) => {
            eprintln!("[qemu] [{:>7.3}s] Failed to load module: {e:?}", t0.elapsed().as_secs_f64());
            return Err(e).with_context(|| format!("failed to load wasm module: {wasm_path}"));
        }
    };
    // A QEMU built with threads imports its (shared) memory.
    let shared_memory_type = module.imports().find_map(|imp| match (imp.module(), imp.name()) {
        ("env", "memory") => imp.ty().memory().cloned(),
        _ => None,
    });
    let threaded = shared_memory_type.is_some();
    if threaded {
        println!("[qemu] [{:>7.3}s] Multi-threaded QEMU: one thread per vCPU", t0.elapsed().as_secs_f64());
    }

    // Core module linker
    let mut linker: wasmtime::Linker<QemuHostState> = wasmtime::Linker::new(&engine);

    // Add WASIp1 imports (wasi_snapshot_preview1::*)
    wasmtime_wasi::p1::add_to_linker_sync(&mut linker, |state| state.wasi_ctx())?;

    // Add QEMU JIT imports (env::wasi_jit_compile, env::wasi_jit_call, env::wasi_jit_drop)
    qemu_jit::add_jit_to_linker(&mut linker)?;

    // Add QEMU GFX imports (env::host_gfx_init, host_gfx_update_framebuffer, host_gfx_resize, host_gfx_poll_events)
    qemu_gfx::add_gfx_to_linker(&mut linker, event_queue)?;

    // Add QEMU's user network (env::host_net_send, host_net_recv), which
    // gives the guest DHCP, DNS, pings and UDP through host sockets.
    crate::qemu_net::add_net_to_linker(&mut linker)?;

    // Build WASI context
    let mut wasi_builder = WasiCtxBuilder::new();
    wasi_builder.inherit_stdio();
    // The multi-threaded QEMU gets as many vCPUs as it can use well
    // (QEMU_SMP, default 4; fewer on small hosts), unless the arguments
    // say: Chromium's processes, X and the kernel then run in parallel.
    // (The single-threaded QEMU would only take turns running them.)
    let mut args: Vec<String> = qemu_args.iter().map(|a| a.to_string()).collect();
    if threaded && !args.iter().any(|a| a == "-smp") {
        let cpus = std::thread::available_parallelism().map_or(2, |n| n.get());
        let smp = std::env::var("QEMU_SMP")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(if cpus >= 8 { 4 } else { 2 })
            .clamp(1, 8);
        println!("[qemu] [{:>7.3}s] {smp} vCPUs (QEMU_SMP)", t0.elapsed().as_secs_f64());
        args.push("-smp".into());
        args.push(smp.to_string());
    }
    wasi_builder.args(&args);
    let saver = saving
        .map(|saving| crate::qemu_save::Saver::for_launch(wasm_path, &args, preopen_dirs, threaded, saving))
        .transpose()?;

    // Forward QEMU's tuning/debug knobs (WASI_DEBUG, WASI_GFX_SCALE,
    // QEMU_DUMP_AT, ...) into the sandbox. Only these prefixes are passed so
    // the host's unrelated environment does not leak into the guest.
    for (key, value) in std::env::vars() {
        if key.starts_with("WASI_") || key.starts_with("QEMU_") {
            wasi_builder.env(&key, &value);
        }
    }
    // Tell QEMU whether this CPU performs aligned 16-byte loads and stores
    // atomically, which QEMU cannot find out from inside WebAssembly (see
    // host_has_atomic128). Unless the user chose with QEMU_ATOMIC128.
    if std::env::var_os("QEMU_ATOMIC128").is_none() && host_has_atomic128() {
        wasi_builder.env("QEMU_ATOMIC128", "1");
    }

    // Pre-open directories so the guest can access disk images, etc.
    for (host_path, guest_path) in preopen_dirs {
        println!("[qemu] [{:>7.3}s] Preopening: {host_path} -> {guest_path}", t0.elapsed().as_secs_f64());
        wasi_builder.preopened_dir(
            host_path,
            guest_path,
            wasmtime_wasi::DirPerms::all(),
            wasmtime_wasi::FilePerms::all(),
        )?;
    }

    let wasi_ctx = wasi_builder.build_p1();

    // Build GFX state, setting the wasi_surface if we have one
    let mut gfx_state = qemu_gfx::QemuGfxState::new();
    if let Some(surf) = surface {
        gfx_state.wasi_surface = Some(Arc::new(surf));
    }
    let gfx = Arc::new(std::sync::Mutex::new(gfx_state));
    let jit_cache = qemu_jit::JitCache::new(&engine);

    if let Some(memory_type) = shared_memory_type {
        if profiling {
            eprintln!("[qemu] QEMU_PROFILE: each vCPU thread reports separately ([qemu-profile vCPU N])");
        }
        let memory = wasmtime::SharedMemory::new(&engine, memory_type)
            .context("creating QEMU's shared memory")?;
        let threads = crate::qemu_threads::QemuThreads::new(&engine, memory.clone(), wasi_ctx, gfx, jit_cache);
        crate::qemu_threads::add_threads_to_linker(&mut linker, &threads)?;
        let mut store = threads.new_store();
        linker.define(&store, "env", "memory", memory)?;
        threads.set_instance_pre(linker.instantiate_pre(&module)?);
        println!("[qemu] [{:>7.3}s] Linker configured", t0.elapsed().as_secs_f64());

        println!("[qemu] [{:>7.3}s] Instantiating module...", t0.elapsed().as_secs_f64());
        let instance = threads.instantiate(&mut store).context("failed to instantiate QEMU module")?;
        println!("[qemu] [{:>7.3}s] Module instantiated", t0.elapsed().as_secs_f64());
        return run_qemu_reactor(store, instance, &linker, &module, t0, stop, saver, true);
    }
    println!("[qemu] [{:>7.3}s] Linker configured", t0.elapsed().as_secs_f64());

    let host_state = QemuHostState {
        wasi: qemu_jit::WasiSlot::Own(wasi_ctx),
        wasi_locked: false,
        jit: QemuJitState::new(jit_cache),
        gfx,
        guest_memory: None,
        guest_table: None,
        pending_exception: false,
        limits: qemu_jit::qemu_store_limits(),
    };

    let mut store = Store::new(&engine, host_state);
    store.limiter(|s| &mut s.limits);
    crate::qemu_profile::attach(&mut store);

    if profiling {
        crate::qemu_profile::start(&engine, &module);
    }
    // Print the profile's last window however QEMU stops.
    struct StopProfiler;
    impl Drop for StopProfiler {
        fn drop(&mut self) {
            crate::qemu_profile::stop();
        }
    }
    let _stop_profiler = StopProfiler;

    // Instantiate
    println!("[qemu] [{:>7.3}s] Instantiating module...", t0.elapsed().as_secs_f64());
    let instance = linker
        .instantiate(&mut store, &module)
        .context("failed to instantiate QEMU module")?;
    println!("[qemu] [{:>7.3}s] Module instantiated", t0.elapsed().as_secs_f64());

    // Cache the guest memory reference in host state for JIT use
    if let Some(wasmtime::Extern::Memory(mem)) = instance.get_export(&mut store, "memory") {
        store.data_mut().guest_memory = Some(qemu_jit::GuestMem::Plain(mem));
    }
    if let Some(wasmtime::Extern::Table(t)) = instance.get_export(&mut store, "__indirect_function_table") {
        store.data_mut().guest_table = Some(t);
    }

    // Reactor builds (wasi_qemu_init/wasi_qemu_step exports) are driven one
    // main-loop iteration at a time; see run_qemu_reactor.
    if instance.get_func(&mut store, "wasi_qemu_step").is_some() {
        return run_qemu_reactor(store, instance, &linker, &module, t0, stop, saver, false);
    }
    // Only a reactor build stops between main-loop steps, where m-browser
    // can pause and save it. An older `_start` build still runs, without.
    if let Some(saver) = saver {
        if saver.is_resuming() {
            anyhow::bail!("{wasm_path} cannot resume a checkpoint: it is not a QEMU reactor build");
        }
        eprintln!("[qemu] note: {wasm_path} is not a QEMU reactor build: it cannot be paused or saved");
    }

    // Get and call _start
    let start_func = instance
        .get_typed_func::<(), ()>(&mut store, "_start")
        .context("failed to find _start export in QEMU module")?;

    println!("[qemu] [{:>7.3}s] Calling _start...", t0.elapsed().as_secs_f64());
    match start_func.call(&mut store, ()) {
        Ok(()) => {
            println!("[qemu] [{:>7.3}s] _start returned successfully", t0.elapsed().as_secs_f64());
        }
        Err(e) => {
            eprintln!("[qemu] [{:>7.3}s] _start failed!", t0.elapsed().as_secs_f64());
            eprintln!("[qemu] Error: {e:?}");
            // Print full causal chain
            let mut source = e.source();
            let mut depth = 1;
            while let Some(cause) = source {
                eprintln!("[qemu]   cause {depth}: {cause}");
                source = cause.source();
                depth += 1;
            }
            return Err(e).context("QEMU _start execution failed");
        }
    }
    Ok(())
}

/// When to move QEMU into a fresh Store (see `migrate_store`).
///
/// Wasmtime frees TB module instances only when their Store is dropped, and
/// an instance keeps its compiled module, with that module's executable
/// memory mappings, alive even after the module has left the module cache.
/// Linux limits a process to vm.max_map_count mappings (65,530 by default);
/// going over makes the next mapping fail and the process abort. So the
/// mapping count itself decides: it is sampled every
/// `MAP_CHECK_INTERVAL` new instances, and a move is made above
/// `MAP_COUNT_SOFT_LIMIT`. One main-loop step creates at most about 1,000
/// instances (~2,000 mappings), well within the remaining headroom.
/// `MIGRATE_AFTER_INSTANCES` bounds the instance count as well: most instances
/// reuse a cached module and add no mappings, but each still holds about
/// 0.4 KB, and every move costs a pause (copying QEMU's memory, ~0.5 s) plus
/// re-instantiating the TBs in use, so moves should not be too frequent.
pub(crate) const MIGRATE_AFTER_INSTANCES: u32 = 100_000;

/// `MIGRATE_AFTER_INSTANCES`, or QEMU_MIGRATE_AFTER=<instances> (for
/// testing moves: they are rare otherwise).
pub(crate) fn migrate_after_instances() -> u32 {
    static LIMIT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("QEMU_MIGRATE_AFTER")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(MIGRATE_AFTER_INSTANCES)
    })
}
pub(crate) const MAP_CHECK_INTERVAL: u32 = 512;
pub(crate) const MAP_COUNT_SOFT_LIMIT: usize = 45_000;

/// Number of memory mappings of this process, if the OS reports it.
pub fn process_map_count() -> Option<usize> {
    let maps = std::fs::read("/proc/self/maps").ok()?;
    Some(maps.iter().filter(|&&b| b == b'\n').count())
}

/// Load QEMU's module, compiled with Cranelift's optimizations.
///
/// The engine compiles at `OptLevel::None` because it compiles hundreds of
/// thousands of tiny translation-block modules, where compile time matters
/// most. QEMU's own code (its interpreter, translator, device models...) runs
/// all session long, so it is worth optimizing: a second engine with the same
/// settings but `OptLevel::Speed` compiles it once, the result is cached on
/// disk, and it is loaded into this engine. (Wasmtime checks that a compiled
/// module suits the engine it is loaded into, and ignores the optimization
/// level, which doesn't change what the code does.)
/// QEMU_WASM_OPT=none skips this and compiles QEMU unoptimized, as before.
fn load_qemu_module(engine: &Engine, config: &Config, wasm_path: &str) -> anyhow::Result<wasmtime::Module> {
    use std::hash::{Hash, Hasher};

    if std::env::var("QEMU_WASM_OPT").as_deref() == Ok("none") {
        return wasmtime::Module::from_file(engine, wasm_path);
    }
    let wasm = std::fs::read(wasm_path).with_context(|| format!("cannot read {wasm_path}"))?;
    let mut speed_config = config.clone();
    speed_config.cranelift_opt_level(wasmtime::OptLevel::Speed);
    let speed_engine = Engine::new(&speed_config)?;

    // The cache key covers the module and every setting the code depends on.
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    wasm.hash(&mut hasher);
    speed_engine.precompile_compatibility_hash().hash(&mut hasher);
    let cache_dir = cache_dir();
    let path = cache_dir.join(format!("qemu-{:016x}.cwasm", hasher.finish()));

    if path.exists() {
        // SAFETY: the file was written below by precompile_module (for this
        // very module and these settings), and wasmtime checks it suits the
        // engine.
        match unsafe { wasmtime::Module::deserialize_file(engine, &path) } {
            Ok(module) => return Ok(module),
            Err(e) => eprintln!("[qemu] cached {} unusable ({e}); recompiling", path.display()),
        }
    }

    let started = std::time::Instant::now();
    eprintln!("[qemu] compiling QEMU's module with optimizations (done once, then cached)...");
    let compiled = speed_engine.precompile_module(&wasm)?;
    eprintln!(
        "[qemu] compiled in {:.1} s; caching it in {}",
        started.elapsed().as_secs_f64(),
        path.display()
    );
    if let Err(e) = store_compiled(&cache_dir, &path, &compiled) {
        eprintln!("[qemu] cannot cache the compiled module: {e}");
    }
    // SAFETY: just compiled by precompile_module, with these settings.
    unsafe { wasmtime::Module::deserialize(engine, &compiled) }
}

/// Whether this CPU performs aligned 16-byte loads and stores atomically.
///
/// WebAssembly has no 128-bit atomic instructions, so QEMU emulates an x86
/// guest's 16-byte atomic accesses (SSE loads and stores, which a guest CPU
/// with AVX guarantees to be atomic) by stopping all other vCPUs and running
/// that one instruction alone. With QEMU_ATOMIC128=1 it uses wasm's 16-byte
/// v128 loads and stores instead, which wasmtime compiles to a single SSE
/// instruction. Intel and AMD guarantee such aligned accesses atomic on
/// processors with AVX, the same property native QEMU checks before it does
/// the same (CPUINFO_ATOMIC_VMOVDQA). Other hosts keep the safe default.
fn host_has_atomic128() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// m-browser's cache: `$XDG_CACHE_HOME/m-browser`, else
/// `~/.cache/m-browser`. QEMU's compiled module and the Asyncify versions
/// of programs (saved_state/asyncify.rs) are kept there.
pub(crate) fn cache_dir() -> std::path::PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("m-browser")
}

/// Write a compiled QEMU module to the cache, keeping only the few most
/// recent ones (each is tens of megabytes).
fn store_compiled(dir: &std::path::Path, path: &std::path::Path, compiled: &[u8]) -> std::io::Result<()> {
    const KEEP: usize = 3;
    std::fs::create_dir_all(dir)?;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, compiled)?;
    std::fs::rename(&tmp, path)?;

    let mut cached: Vec<(std::time::SystemTime, std::path::PathBuf)> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("qemu-") && n.ends_with(".cwasm"))
        })
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .collect();
    cached.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, old) in cached.into_iter().skip(KEEP) {
        let _ = std::fs::remove_file(old);
    }
    Ok(())
}

/// How long QEMU gets to shut down once asked to quit.
const QUIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Drive a QEMU build linked as a WASI reactor: `_initialize`, then
/// `wasi_qemu_init`, then `wasi_qemu_step` until it returns an exit status.
///
/// Because control returns here between main-loop iterations, no wasm frames
/// are live, which makes it safe to move QEMU into a new Store whenever the
/// per-TB JIT instances pile up (see `migrate_store`).
///
/// Setting `stop` makes QEMU quit: it powers the guest off and closes its
/// disk images, then this returns.
fn run_qemu_reactor(
    mut store: Store<qemu_jit::QemuHostState>,
    mut instance: wasmtime::Instance,
    linker: &wasmtime::Linker<qemu_jit::QemuHostState>,
    module: &wasmtime::Module,
    t0: std::time::Instant,
    stop: Option<Arc<AtomicBool>>,
    mut saver: Option<crate::qemu_save::Saver>,
    threaded: bool,
) -> anyhow::Result<()> {
    println!("[qemu] [{:>7.3}s] Initializing (reactor)...", t0.elapsed().as_secs_f64());
    instance
        .get_typed_func::<(), ()>(&mut store, "_initialize")
        .context("reactor module has no _initialize export")?
        .call(&mut store, ())
        .context("QEMU _initialize failed")?;
    let init = instance
        .get_typed_func::<(), i32>(&mut store, "wasi_qemu_init")?
        .call(&mut store, ());
    let rc = match init {
        Ok(rc) => rc,
        // QEMU calls exit() when it cannot start, e.g. over a bad option or a
        // disk image it cannot open, after printing why.
        Err(e) => match e.downcast_ref::<wasmtime_wasi::I32Exit>() {
            Some(exit) => anyhow::bail!(
                "QEMU exited during startup with status {} (its error message is above)",
                exit.0
            ),
            None => return Err(e).context("QEMU init failed"),
        },
    };
    if rc != 0 {
        anyhow::bail!("wasi_qemu_init returned {rc}");
    }
    println!("[qemu] [{:>7.3}s] Running", t0.elapsed().as_secs_f64());
    if let Some(saver) = &mut saver {
        saver.after_init(&mut store, &instance).context("cannot resume the checkpoint")?;
    }

    let mut step = instance.get_typed_func::<(), i32>(&mut store, "wasi_qemu_step")?;
    let mut next_map_check = MAP_CHECK_INTERVAL;
    // Set once QEMU has been asked to quit, with the time it has to do so.
    let mut quit_deadline: Option<std::time::Instant> = None;
    // QEMU_JIT_STATS: report the JIT's statistics every minute.
    let mut last_jit_report =
        std::env::var_os("QEMU_JIT_STATS").map(|_| std::time::Instant::now());
    loop {
        if quit_deadline.is_none() && stop.as_ref().is_some_and(|s| s.load(Ordering::Relaxed)) {
            // Let QEMU power the guest off and close its disk images, so
            // they stay consistent, before the instance is dropped.
            match instance.get_typed_func::<(), ()>(&mut store, "wasi_qemu_quit") {
                Ok(quit) => {
                    println!("[qemu] asking QEMU to quit");
                    quit.call(&mut store, ()).context("wasi_qemu_quit failed")?;
                    quit_deadline = Some(std::time::Instant::now() + QUIT_TIMEOUT);
                }
                Err(_) => {
                    println!("[qemu] stopped (this QEMU build cannot quit cleanly)");
                    return Ok(());
                }
            }
        }
        if quit_deadline.is_some_and(|d| std::time::Instant::now() > d) {
            eprintln!("[qemu] QEMU did not quit within {QUIT_TIMEOUT:?}; stopping it");
            return Ok(());
        }

        let status = match step.call(&mut store, ()) {
            Ok(status) => status,
            Err(e) => {
                // exit() inside QEMU surfaces as an I32Exit error.
                if let Some(exit) = e.downcast_ref::<wasmtime_wasi::I32Exit>() {
                    println!("[qemu] exited with status {}", exit.0);
                    return Ok(());
                }
                eprintln!("[qemu] [{:>7.3}s] step failed: {e:?}", t0.elapsed().as_secs_f64());
                return Err(e).context("QEMU execution failed");
            }
        };
        if status >= 0 {
            println!("[qemu] exited with status {status}");
            return Ok(());
        }

        if let Some(saver) = &mut saver {
            saver.between_steps(&mut store, &instance);
        }
        if let Some(last) = &mut last_jit_report {
            if last.elapsed() >= std::time::Duration::from_secs(60) {
                *last = std::time::Instant::now();
                report_jit_stats(&store.data().jit);
            }
        }
        if threaded {
            // No TB runs on the main thread: its Store never needs moving
            // (the vCPU threads move theirs, see qemu_threads.rs).
            continue;
        }

        let instances = store.data().jit.instances_in_store;
        let mut migrate = instances >= migrate_after_instances();
        if !migrate && instances >= next_map_check {
            next_map_check = instances + MAP_CHECK_INTERVAL;
            migrate = process_map_count().is_some_and(|n| n > MAP_COUNT_SOFT_LIMIT);
        }
        if migrate {
            next_map_check = MAP_CHECK_INTERVAL;
            let (new_store, new_instance) = migrate_store(store, instance, linker, module)?;
            store = new_store;
            instance = new_instance;
            step = instance.get_typed_func::<(), i32>(&mut store, "wasi_qemu_step")?;

            // The cached modules are what remains mapped now. If they alone
            // use most of the budget, moves would repeat constantly: trim.
            if process_map_count().is_some_and(|n| n > MAP_COUNT_SOFT_LIMIT * 2 / 3) {
                let mut jit = store.data().jit.cache.lock().unwrap();
                let keep = jit.module_cache_len() / 2;
                jit.shrink_module_cache(keep);
                eprintln!(
                    "[qemu-jit] module cache trimmed to {keep} modules; {} memory mappings",
                    process_map_count().unwrap_or(0)
                );
            }
        }
    }
}

/// Move a QEMU reactor instance into a fresh Store, freeing every per-TB JIT
/// module instance accumulated in the old one.
///
/// Must only be called between `wasi_qemu_step` calls, when no wasm frames
/// are live. QEMU's state lives in its linear memory (the only mutable
/// global, `__stack_pointer`, is back at its initial value between calls),
/// so copying memory into a new instance of the same module reproduces it.
/// Host-side state (WASI files, display, input queue) moves with the Store
/// data. QEMU is then told to forget its compiled-TB handles.
pub fn migrate_store(
    mut store: Store<qemu_jit::QemuHostState>,
    instance: wasmtime::Instance,
    linker: &wasmtime::Linker<qemu_jit::QemuHostState>,
    module: &wasmtime::Module,
) -> anyhow::Result<(Store<qemu_jit::QemuHostState>, wasmtime::Instance)> {
    let started = std::time::Instant::now();

    let memory = instance
        .get_memory(&mut store, "memory")
        .context("QEMU module has no memory export")?;
    // Memory grown beyond the module's initial size starts out zeroed, so
    // only its non-zero parts need copying; skipping guest RAM that was never
    // used saves time and keeps the new store's resident size down. The
    // initial memory holds the data segments, which instantiation has just
    // re-initialised, so that part is always copied in full.
    let initial = match module.get_export("memory") {
        Some(wasmtime::ExternType::Memory(m)) => (m.minimum() as usize).saturating_mul(65536),
        _ => usize::MAX,
    };
    let image = nonzero_runs(memory.data(&store), initial);
    let image_len = memory.data_size(&store);
    let copied: usize = image.iter().map(|(_, run)| run.len()).sum();
    let freed = store.data().jit.instances_in_store;

    // Dropping the old Store here is what actually frees the TB instances.
    let mut state = store.into_data();
    state.release_wasi();
    state.jit.reset_for_new_store();
    state.guest_memory = None;
    state.guest_table = None;
    state.pending_exception = false;

    let mut store = Store::new(module.engine(), state);
    store.limiter(|s| &mut s.limits);
    crate::qemu_profile::attach(&mut store);
    let instance = linker
        .instantiate(&mut store, module)
        .context("re-instantiating QEMU in a fresh store")?;
    let memory = instance
        .get_memory(&mut store, "memory")
        .context("QEMU module has no memory export")?;
    let have = memory.data_size(&store);
    if image_len > have {
        let pages = ((image_len - have) as u64).div_ceil(65536);
        memory.grow(&mut store, pages).context("growing memory in the fresh store")?;
    }
    let data = memory.data_mut(&mut store);
    for (offset, run) in &image {
        data[*offset..*offset + run.len()].copy_from_slice(run);
    }
    drop(image);
    store.data_mut().guest_memory = Some(qemu_jit::GuestMem::Plain(memory));
    if let Some(wasmtime::Extern::Table(t)) = instance.get_export(&mut store, "__indirect_function_table") {
        store.data_mut().guest_table = Some(t);
    }

    instance
        .get_typed_func::<(), ()>(&mut store, "wasi_qemu_jit_reset")?
        .call(&mut store, ())
        .context("wasi_qemu_jit_reset failed")?;

    eprintln!(
        "[qemu] moved QEMU to a fresh store: {} of {} MiB copied, {} TB modules freed, {:.0} ms",
        copied >> 20,
        image_len >> 20,
        freed,
        started.elapsed().as_secs_f64() * 1e3
    );
    report_jit_stats(&store.data().jit);
    Ok((store, instance))
}

/// Print the JIT's statistics: at each Store migration, and every minute
/// with QEMU_JIT_STATS set.
fn report_jit_stats(store_jit: &qemu_jit::QemuJitState) {
    // Each compiled module holds executable mappings, which count
    // against vm.max_map_count (usually 65530), so keep an eye on them.
    let maps = process_map_count().map_or_else(|| "?".into(), |n| n.to_string());
    let jit = store_jit.cache.lock().unwrap();
    eprintln!(
        "[qemu-jit] compiled {} TBs in {:.1} s total, {} in the background in {} modules ({:.1} s of other threads), \
         {} reused from cache, {} loads shared an instance; {} instances in the store; {} memory mappings",
        jit.stats_compiled,
        jit.stats_compile_time.as_secs_f64(),
        jit.background_compiled(),
        jit.background_batches(),
        jit.background_compile_time().as_secs_f64(),
        jit.stats_cache_hits,
        store_jit.stats_shared,
        store_jit.instances_in_store,
        maps
    );
    if let Some(disk) = &jit.disk {
        eprintln!("[qemu-jit] {}", disk.report());
    }
    if std::env::var_os("QEMU_JIT_STATS").is_some() {
        let labels = ["<512B", "<1K", "<2K", "<4K", ">=4K"];
        let parts: Vec<String> = jit
            .stats_by_size
            .iter()
            .zip(labels)
            .filter(|((n, _, _), _)| *n > 0)
            .map(|((n, t, b), l)| {
                format!("{l}: {n} x {:.2} ms avg {} B", t.as_secs_f64() * 1e3 / *n as f64, b / n)
            })
            .collect();
        eprintln!("[qemu-jit] compile cost by size: {}", parts.join(", "));
    }
}

/// The parts of `data` to copy into a fresh instance's memory, as
/// (offset, bytes) runs of whole 64 KiB chunks: everything below
/// `dense_below`, and above it the chunks that are not all zeros.
fn nonzero_runs(data: &[u8], dense_below: usize) -> Vec<(usize, Vec<u8>)> {
    const CHUNK: usize = 64 * 1024;
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for (i, chunk) in data.chunks(CHUNK).enumerate() {
        let (start, end) = (i * CHUNK, i * CHUNK + chunk.len());
        if start >= dense_below {
            // SAFETY: any bit pattern is a valid u64.
            let (head, words, tail) = unsafe { chunk.align_to::<u64>() };
            let zero = head.iter().all(|&b| b == 0)
                && words.iter().fold(0, |acc, &w| acc | w) == 0
                && tail.iter().all(|&b| b == 0);
            if zero {
                continue;
            }
        }
        match ranges.last_mut() {
            Some((_, last_end)) if *last_end == start => *last_end = end,
            _ => ranges.push((start, end)),
        }
    }
    ranges
        .into_iter()
        .map(|(start, end)| (start, data[start..end].to_vec()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use std::time::Duration;

    /// The mechanism behind pausing a component, on a component's engine
    /// and store setup: an endless loop that counts through a host call
    /// stops counting while paused, its clock stands still, and a stop
    /// makes it trap.
    #[test]
    fn epochs_pause_resume_and_stop_running_wasm() {
        let control = ComponentControl::new().unwrap();
        let module = wasmtime::Module::new(
            &control.engine,
            wat::parse_str(
                r#"(module (import "host" "tick" (func $tick))
                     (func (export "run") (loop $again (call $tick) (br $again))))"#,
            )
            .unwrap(),
        )
        .unwrap();
        let ticks = Arc::new(AtomicU64::new(0));
        let mut linker: wasmtime::Linker<()> = wasmtime::Linker::new(&control.engine);
        let counter = ticks.clone();
        linker
            .func_wrap("host", "tick", move || {
                counter.fetch_add(1, Ordering::Relaxed);
            })
            .unwrap();
        let mut store = Store::new(&control.engine, ());
        store.set_epoch_deadline(1);
        let at = Arc::clone(&control);
        store.epoch_deadline_callback(move |_| Ok(at.at_epoch()));
        let run = std::thread::spawn(move || {
            pollster::block_on(async {
                let instance = linker.instantiate_async(&mut store, &module).await?;
                let run = instance.get_typed_func::<(), ()>(&mut store, "run")?;
                run.call_async(&mut store, ()).await
            })
        });

        let count = || ticks.load(Ordering::Relaxed);
        let wait_for = |what: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !what() {
                assert!(std::time::Instant::now() < deadline, "timed out");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        wait_for(&|| count() > 1000);

        control.pause();
        std::thread::sleep(Duration::from_millis(50));
        let (paused_at, clock_at) = (count(), control.clock.now_ns());
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(count(), paused_at, "no wasm runs while paused");
        assert_eq!(control.clock.now_ns(), clock_at, "the clock stands still while paused");
        assert!(control.is_paused());

        control.resume();
        wait_for(&|| count() > paused_at + 1000);
        assert!(control.clock.now_ns() > clock_at);

        control.pause();
        control.stop();
        let error = run.join().unwrap().expect_err("a stopped program traps");
        assert_eq!(error.downcast_ref::<wasmtime::Trap>(), Some(&wasmtime::Trap::Interrupt), "{error:?}");
        assert!(control.is_stopped());
    }
}
