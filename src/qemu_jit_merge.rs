//! Several translation blocks in one wasm module.
//!
//! QEMU hands m-browser each translation block (TB) as a module of its own:
//! one function, `start`, importing QEMU's memory (`env.buffer`) and
//! function table (`env.table`). Compiled one by one, every TB becomes a
//! wasmtime `Module`, and every Module maps its machine code into memory
//! with mappings of its own (about two). Linux limits a process to
//! `vm.max_map_count` mappings (65,530 by default), and m-browser moves QEMU
//! to a fresh Store well before that (`MAP_COUNT_SOFT_LIMIT`), which throws
//! away every TB instance. So the number of compiled Modules alive at once,
//! not compile time, limits how much guest code can run compiled.
//!
//! `merge` puts N TB modules into one, with N functions exported as `t0`,
//! `t1`... Compiled once, N TBs then cost the mappings of one Module, one
//! instance per Store, and one compile's fixed cost.
//!
//! ```text
//! TB module k (from QEMU)          merged module
//!   type 0: (i32) -> i32             types of TB 0, then of TB 1, ...
//!   types 1..: its helpers'          (TB k's type i becomes base_k + i)
//!   import env.buffer, env.table     the same imports (all TBs must agree)
//!   func 0: type 0, export "start"   func k: type base_k, export "tk"
//!   body: ... call_indirect i ...    body: ... call_indirect base_k + i ...
//! ```
//!
//! The only thing in a body that depends on the module is the type index of
//! `call_indirect` (helper calls), so each body is walked instruction by
//! instruction and those indices are renumbered. The walker knows the
//! instructions QEMU's backend emits (the same set its interpreter accepts,
//! tcg/wasm32/wasi-interp.c.inc in qemu-wasi) and a few more; on anything
//! else `merge` gives up and the TBs are compiled one by one, as before.

/// The export name of TB `index` in a merged module.
pub fn export_name(index: u32) -> String {
    format!("t{index}")
}

/// One TB module, split into the parts `merge` needs.
struct TbParts<'a> {
    /// Number of types, and their encodings (after the count).
    type_count: u32,
    types: &'a [u8],
    /// The import section's contents.
    imports: &'a [u8],
    /// The function's body: local declarations and expression (after the
    /// body's size).
    body: &'a [u8],
}

/// Merge TB modules into one module exporting TB k as `export_name(k)`.
/// `None` if one of them is not shaped like QEMU's TB modules.
pub fn merge(tbs: &[&[u8]]) -> Option<Vec<u8>> {
    let parts: Vec<TbParts> = tbs.iter().map(|tb| split(tb)).collect::<Option<_>>()?;
    let first = parts.first()?;
    if parts.iter().any(|p| p.imports != first.imports) {
        return None;
    }

    let mut types = Vec::new();
    let mut functions = Vec::new();
    let mut exports = Vec::new();
    let mut code = Vec::new();
    let mut base = 0u32;
    for (k, p) in parts.iter().enumerate() {
        types.extend_from_slice(p.types);
        // Function k has the TB's type 0, now at `base`.
        write_u32(&mut functions, base);
        let name = export_name(k as u32);
        write_u32(&mut exports, name.len() as u32);
        exports.extend_from_slice(name.as_bytes());
        exports.push(0x00); // a function
        write_u32(&mut exports, k as u32);
        let body = rebase_body(p.body, base)?;
        write_u32(&mut code, body.len() as u32);
        code.extend_from_slice(&body);
        base = base.checked_add(p.type_count)?;
    }

    let n = parts.len() as u32;
    let mut module = b"\0asm\x01\0\0\0".to_vec();
    section(&mut module, 1, base, &types);
    section_raw(&mut module, 2, first.imports);
    section(&mut module, 3, n, &functions);
    section(&mut module, 7, n, &exports);
    section(&mut module, 10, n, &code);
    Some(module)
}

/// Check that `tb` is a TB module and find its parts.
fn split(tb: &[u8]) -> Option<TbParts<'_>> {
    let mut r = Reader { bytes: tb, pos: 0 };
    if r.take(8)? != b"\0asm\x01\0\0\0" {
        return None;
    }
    let (mut types, mut imports, mut body) = (None, None, None);
    let mut type_count = 0;
    while r.pos < tb.len() {
        let id = r.byte()?;
        let size = r.u32()? as usize;
        let contents = r.take(size)?;
        let mut s = Reader { bytes: contents, pos: 0 };
        match id {
            1 => {
                type_count = s.u32()?;
                types = Some(&contents[s.pos..]);
            }
            2 => imports = Some(contents),
            // One function, of type 0.
            3 if contents == [1, 0] => {}
            // Its export is replaced; custom sections (names) are dropped.
            0 | 7 => {}
            10 => {
                if s.u32()? != 1 {
                    return None;
                }
                let size = s.u32()? as usize;
                let b = s.take(size)?;
                if s.pos != contents.len() {
                    return None;
                }
                body = Some(b);
            }
            // Anything else (globals, a start function, data...) is not a
            // TB module of today's QEMU.
            _ => return None,
        }
    }
    Some(TbParts { type_count, types: types?, imports: imports?, body: body? })
}

/// A copy of a function body whose `call_indirect` type indices are
/// increased by `base`; `None` on an instruction the walker does not know.
fn rebase_body(body: &[u8], base: u32) -> Option<Vec<u8>> {
    let mut r = Reader { bytes: body, pos: 0 };
    let mut out = Vec::with_capacity(body.len() + 16);
    // Local declarations: count, then (number, type) pairs.
    let groups = r.u32()?;
    for _ in 0..groups {
        r.u32()?;
        r.byte()?;
    }
    out.extend_from_slice(&body[..r.pos]);

    while r.pos < body.len() {
        let start = r.pos;
        let op = r.byte()?;
        match op {
            // No immediates: unreachable, nop, else, end, return, drop,
            // select, and the numeric instructions.
            0x00 | 0x01 | 0x05 | 0x0b | 0x0f | 0x1a | 0x1b | 0x45..=0xc4 => {}
            // block, loop, if: an empty or value block type (a type index
            // would need renumbering too; QEMU does not emit them).
            0x02..=0x04 => match r.byte()? {
                0x40 | 0x7f | 0x7e | 0x7d | 0x7c | 0x7b | 0x70 | 0x6f => {}
                _ => return None,
            },
            // br, br_if, local.get/set/tee: one index.
            0x0c | 0x0d | 0x20..=0x22 => {
                r.u32()?;
            }
            // call_indirect, return_call_indirect: type index, table index.
            0x11 | 0x13 => {
                let ty = r.u32()?.checked_add(base)?;
                let table = r.u32()?;
                out.push(op);
                write_u32(&mut out, ty);
                write_u32(&mut out, table);
                continue;
            }
            // Loads and stores: alignment and offset (no memory index).
            0x28..=0x3e => {
                if r.u32()? & 0x40 != 0 {
                    return None;
                }
                r.u32()?;
            }
            // memory.size, memory.grow: memory 0.
            0x3f | 0x40 => {
                if r.byte()? != 0 {
                    return None;
                }
            }
            0x41 => r.leb()?,
            0x42 => r.leb()?,
            0x43 => {
                r.take(4)?;
            }
            0x44 => {
                r.take(8)?;
            }
            // Saturating truncations.
            0xfc => {
                if r.u32()? > 7 {
                    return None;
                }
            }
            // Threads: atomic.fence, and atomic accesses (a memarg).
            0xfe => match r.u32()? {
                0x03 => {
                    r.byte()?;
                }
                0x00..=0x02 | 0x10..=0x4e => {
                    r.u32()?;
                    r.u32()?;
                }
                _ => return None,
            },
            _ => return None,
        }
        out.extend_from_slice(&body[start..r.pos]);
    }
    Some(out)
}

/// Append a section with a count followed by `items`.
fn section(module: &mut Vec<u8>, id: u8, count: u32, items: &[u8]) {
    let mut contents = Vec::with_capacity(items.len() + 5);
    write_u32(&mut contents, count);
    contents.extend_from_slice(items);
    section_raw(module, id, &contents);
}

fn section_raw(module: &mut Vec<u8>, id: u8, contents: &[u8]) {
    module.push(id);
    write_u32(module, contents.len() as u32);
    module.extend_from_slice(contents);
}

fn write_u32(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn byte(&mut self) -> Option<u8> {
        let b = *self.bytes.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let s = self.bytes.get(self.pos..end)?;
        self.pos = end;
        Some(s)
    }

    /// An unsigned LEB128 number of at most 32 bits.
    fn u32(&mut self) -> Option<u32> {
        let mut v = 0u64;
        for shift in (0..35).step_by(7) {
            let b = self.byte()?;
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return u32::try_from(v).ok();
            }
        }
        None
    }

    /// Skip a LEB128 number (signed or not) of at most 10 bytes.
    fn leb(&mut self) -> Option<()> {
        for _ in 0..10 {
            if self.byte()? & 0x80 == 0 {
                return Some(());
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasmtime::{Engine, Instance, Memory, MemoryType, Module, Store, Table, TableType};

    /// A TB-like module: QEMU's imports, a helper type, and a call through
    /// the table with that type.
    fn tb(helper_result: &str, add: i32) -> Vec<u8> {
        wat::parse_str(format!(
            r#"(module
                 (type $tb (func (param i32) (result i32)))
                 (type $helper (func (param i32) (result {helper_result})))
                 (import "env" "buffer" (memory 1))
                 (import "env" "table" (table 1 funcref))
                 (func (export "start") (type $tb) (local i64)
                   block (result i32)
                     local.get 0
                     i32.const 4
                     i32.store offset=8
                     local.get 0
                     i32.const 0
                     call_indirect (type $helper)
                     {convert}
                     i32.const {add}
                     i32.add
                   end))"#,
            convert = if helper_result == "i64" { "i32.wrap_i64" } else { "" },
        ))
        .unwrap()
    }

    #[test]
    fn merged_tbs_keep_their_helper_types() {
        let a = tb("i32", 1);
        let b = tb("i64", 100);
        let merged = merge(&[&a, &b]).expect("TB-like modules merge");

        let engine = Engine::default();
        let module = Module::new(&engine, &merged).unwrap();
        let mut store = Store::new(&engine, ());
        let memory = Memory::new(&mut store, MemoryType::new(1, None)).unwrap();
        let table = Table::new(&mut store, TableType::new(wasmtime::RefType::FUNCREF, 2, None), wasmtime::Ref::Func(None))
            .unwrap();
        let instance = Instance::new(&mut store, &module, &[memory.into(), table.into()]).unwrap();

        // Helper in slot 0: x * 2, as i32 for TB 0 and as i64 for TB 1.
        let double32 = wasmtime::Func::wrap(&mut store, |x: i32| x * 2);
        table.set(&mut store, 0, wasmtime::Ref::Func(Some(double32))).unwrap();
        let t0 = instance.get_typed_func::<i32, i32>(&mut store, &export_name(0)).unwrap();
        assert_eq!(t0.call(&mut store, 5).unwrap(), 11);

        let double64 = wasmtime::Func::wrap(&mut store, |x: i32| i64::from(x) * 2);
        table.set(&mut store, 0, wasmtime::Ref::Func(Some(double64))).unwrap();
        let t1 = instance.get_typed_func::<i32, i32>(&mut store, &export_name(1)).unwrap();
        assert_eq!(t1.call(&mut store, 5).unwrap(), 110);
        // TB 0 still checks for its own helper type: the i64 helper traps.
        assert!(t0.call(&mut store, 5).is_err());
        let mut bytes = [0u8; 4];
        memory.read(&store, 13, &mut bytes).unwrap();
        assert_eq!(bytes, 4u32.to_le_bytes());
    }

    #[test]
    fn unknown_modules_are_not_merged() {
        let a = tb("i32", 1);
        let with_global = wat::parse_str(
            r#"(module (import "env" "buffer" (memory 1)) (import "env" "table" (table 1 funcref))
                 (global i32 (i32.const 0)) (func (export "start") (param i32) (result i32) i32.const 0))"#,
        )
        .unwrap();
        assert!(merge(&[&a, &with_global]).is_none());
        let other_imports = wat::parse_str(
            r#"(module (import "env" "buffer" (memory 2)) (import "env" "table" (table 1 funcref))
                 (func (export "start") (param i32) (result i32) i32.const 0))"#,
        )
        .unwrap();
        assert!(merge(&[&a, &other_imports]).is_none());
        assert!(merge(&[&a[..20]]).is_none());
        assert!(merge(&[]).is_none());
    }

    /// Real TB modules (`QEMU_JIT_DUMP` output, say) in the directory
    /// QEMU_TB_SAMPLES: merged in batches of 64 and compiled.
    /// `QEMU_TB_SAMPLES=<dir> cargo test --release --offline -- --ignored real_tbs`
    #[test]
    #[ignore]
    fn real_tbs_merge_and_compile() {
        let dir = std::env::var("QEMU_TB_SAMPLES").expect("QEMU_TB_SAMPLES=<dir of .wasm files>");
        let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
        files.sort();
        let tbs: Vec<Vec<u8>> = files.iter().map(|f| std::fs::read(f).unwrap()).collect();
        let mut config = wasmtime::Config::default();
        config.cranelift_opt_level(wasmtime::OptLevel::None);
        config.shared_memory(true);
        let engine = Engine::new(&config).unwrap();
        let started = std::time::Instant::now();
        for batch in tbs.chunks(64) {
            let refs: Vec<&[u8]> = batch.iter().map(|t| &t[..]).collect();
            let merged = merge(&refs).expect("real TBs merge");
            let module = Module::new(&engine, &merged).expect("merged module compiles");
            assert_eq!(module.exports().count(), batch.len());
        }
        eprintln!("{} TBs merged and compiled in {:?}", tbs.len(), started.elapsed());
        let started = std::time::Instant::now();
        for tb in &tbs[..256] {
            Module::new(&engine, tb).unwrap();
        }
        eprintln!("256 TBs compiled one by one in {:?}", started.elapsed());
    }
}
