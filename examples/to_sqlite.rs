//! Export selected HPROF data into a SQLite database so it can be queried with SQL.
//!
//! This is a streaming, low-memory exporter: it never holds the object graph in RAM.
//!
//! ```text
//! cargo run --release --example to_sqlite -- <dump.hprof> <out.sqlite> [--refs] [--strings] [--limit N]
//! ```
//!
//! Tables:
//!   meta(key, value)                  dump summary and counters
//!   classes(id, name, super_id, loader_id, instance_size, is_array)
//!   class_fields(class_id, ordinal, name, type)
//!   fields(id, name)                  field-name dictionary used by refs
//!   objects(id, kind, class_id, class_name, array_len, shallow_size)
//!   refs(src_id, field_id, dst_id)    only with --refs (~90M non-null edges for this dump)
//!   gc_roots(object_id, kind)
//!   strings(object_id, value)         only with --strings
//!
//! Useful queries for this dump:
//!   -- which fields on DataRowImpl's hierarchy look like a name?
//!   SELECT c.name, f.name FROM classes c JOIN class_fields f ON f.class_id = c.id
//!   WHERE c.name LIKE '%DataRowImpl%' OR lower(f.name) LIKE '%name%';
//!
//!   -- who references a given object id?
//!   SELECT s.class_name, f.name, r.src_id
//!   FROM refs r JOIN objects s ON s.id = r.src_id JOIN fields f ON f.id = r.field_id
//!   WHERE r.dst_id = 0x7800000d8;
//!
//!   -- what does a given object reference?
//!   SELECT f.name, d.class_name, r.dst_id
//!   FROM refs r JOIN objects d ON d.id = r.dst_id JOIN fields f ON f.id = r.field_id
//!   WHERE r.src_id = 0x7800000d8;

use anyhow::{Context, Result};
use jvm_hprof::{
    heap_dump::{FieldType, PrimitiveArrayType, SubRecord},
    parse_hprof, IdSize,
};
use rusqlite::{params, Connection};
use std::collections::{BTreeSet, HashMap};
use std::time::Instant;

const OBJECT_BATCH: usize = 250_000;
const REF_BATCH: usize = 2_000_000;
const TEXT_BATCH_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone)]
struct ClassInfo {
    super_id: u64,
    loader_id: u64,
    instance_size: u32,
    fields: Vec<(String, FieldType)>,
}

type Layout = Vec<(String, FieldType, usize)>;

struct Layouts {
    by_class: HashMap<u64, Layout>,
    field_ids: HashMap<String, i64>,
}

impl Layouts {
    fn get(&self, class_id: u64) -> &[(String, FieldType, usize)] {
        self.by_class
            .get(&class_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn field_id(&self, name: &str) -> i64 {
        self.field_ids.get(name).copied().unwrap_or(0)
    }
}

#[derive(Default)]
struct Pending {
    objects: Vec<(i64, &'static str, Option<i64>, String, i64, i64)>,
    refs: Vec<(i64, i64, i64)>,
    char_text: Vec<(i64, String)>,
    string_values: Vec<(i64, i64)>,
    roots: Vec<(i64, &'static str)>,
    text_bytes: usize,
}

fn field_size(ty: FieldType, id_size: usize) -> usize {
    match ty {
        FieldType::ObjectId => id_size,
        FieldType::Boolean | FieldType::Byte => 1,
        FieldType::Char | FieldType::Short => 2,
        FieldType::Float | FieldType::Int => 4,
        FieldType::Double | FieldType::Long => 8,
    }
}

fn primitive_size(ty: PrimitiveArrayType) -> usize {
    match ty {
        PrimitiveArrayType::Boolean | PrimitiveArrayType::Byte => 1,
        PrimitiveArrayType::Char | PrimitiveArrayType::Short => 2,
        PrimitiveArrayType::Float | PrimitiveArrayType::Int => 4,
        PrimitiveArrayType::Double | PrimitiveArrayType::Long => 8,
    }
}

fn read_id(bytes: &[u8], off: usize, id_size: usize) -> Option<u64> {
    match id_size {
        8 => bytes
            .get(off..off + 8)
            .map(|b| u64::from_be_bytes(b.try_into().unwrap())),
        4 => bytes
            .get(off..off + 4)
            .map(|b| u32::from_be_bytes(b.try_into().unwrap()) as u64),
        _ => None,
    }
}

/// Build flattened field layouts. Objects serialize concrete fields first, then
/// superclass fields, so offsets start at the concrete class.
fn build_layouts(classes: &HashMap<u64, ClassInfo>, id_size: usize) -> HashMap<u64, Layout> {
    let mut out = HashMap::with_capacity(classes.len());
    for class_id in classes.keys() {
        let mut chain = Vec::new();
        let mut cur = Some(*class_id);
        let mut guard = 0;
        while let Some(id) = cur {
            let Some(info) = classes.get(&id) else { break };
            chain.push(info);
            cur = (info.super_id != 0).then_some(info.super_id);
            guard += 1;
            if guard > 64 {
                break;
            }
        }
        let mut layout = Vec::new();
        let mut offset = 0;
        for info in chain {
            for (name, ty) in &info.fields {
                layout.push((name.clone(), *ty, offset));
                offset += field_size(*ty, id_size);
            }
        }
        out.insert(*class_id, layout);
    }
    out
}

fn decode_chars(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let hprof_path = args
        .next()
        .unwrap_or_else(|| "oom.hprof".to_string());
    let db_path = args
        .next()
        .unwrap_or_else(|| "/tmp/opencode/oom.sqlite".to_string());
    let mut export_refs = false;
    let mut export_strings = false;
    let mut limit_objects: Option<usize> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--refs" => export_refs = true,
            "--strings" => export_strings = true,
            "--limit" => {
                limit_objects = Some(
                    args.next()
                        .ok_or_else(|| anyhow::anyhow!("--limit needs a number"))?
                        .parse()
                        .context("invalid --limit")?,
                )
            }
            other => return Err(anyhow::anyhow!("unknown argument {other:?}")),
        }
    }

    let started = Instant::now();
    let file = std::fs::File::open(&hprof_path)
        .with_context(|| format!("opening {hprof_path}"))?;
    let mmap = unsafe { memmap2::Mmap::map(&file)? };
    eprintln!("mapped {hprof_path} ({:.1} MB)", mmap.len() as f64 / 1e6);

    let hprof = match parse_hprof(&mmap) {
        Ok(h) => h,
        Err(e) => return Err(anyhow::anyhow!("parse error: {e:?}")),
    };
    let id_size = match hprof.header().id_size() {
        IdSize::U32 => 4,
        IdSize::U64 => 8,
    };
    let header_label = hprof
        .header()
        .label()
        .map(str::to_string)
        .unwrap_or_default();

    // ---- pass 1: UTF-8 constants (needed to name classes/fields) ----------
    let mut utf8: HashMap<u64, String> = HashMap::new();
    for record in hprof.records_iter() {
        let Ok(record) = record else { continue };
        if let Some(Ok(u)) = record.as_utf_8() {
            if let Ok(text) = u.text_as_str() {
                utf8.insert(u.name_id().id(), text.to_string());
            }
        }
    }
    eprintln!("utf8 strings: {}", utf8.len());

    // ---- pass 2: class metadata ------------------------------------------
    let mut load_names: HashMap<u64, String> = HashMap::new();
    let mut classes: HashMap<u64, ClassInfo> = HashMap::new();
    for record in hprof.records_iter() {
        let Ok(record) = record else { continue };
        if let Some(Ok(l)) = record.as_load_class() {
            if let Some(name) = utf8.get(&l.class_name_id().id()) {
                load_names.insert(l.class_obj_id().id(), name.clone());
            }
            continue;
        }
        let Some(Ok(seg)) = record.as_heap_dump_segment() else {
            continue;
        };
        for sub in seg.sub_records() {
            let Ok(SubRecord::Class(c)) = sub else { continue };
            let mut fields = Vec::new();
            for f in c.instance_field_descriptors().flatten() {
                let name = utf8
                    .get(&f.name_id().id())
                    .cloned()
                    .unwrap_or_else(|| format!("<0x{:x}>", f.name_id().id()));
                fields.push((name, f.field_type()));
            }
            classes.insert(
                c.obj_id().id(),
                ClassInfo {
                    super_id: c.super_class_obj_id().map(|i| i.id()).unwrap_or(0),
                    loader_id: c.class_loader_obj_id().map(|i| i.id()).unwrap_or(0),
                    instance_size: c.instance_size_bytes(),
                    fields,
                },
            );
        }
    }
    eprintln!(
        "loaded classes: {}, class dumps: {}, layouts ready in {:.1}s",
        load_names.len(),
        classes.len(),
        started.elapsed().as_secs_f64()
    );

    let mut layouts = Layouts {
        by_class: build_layouts(&classes, id_size),
        field_ids: HashMap::new(),
    };

    // Build the field-name dictionary once so refs can stay numeric.
    let mut field_names = BTreeSet::new();
    for layout in layouts.by_class.values() {
        for (name, _, _) in layout {
            field_names.insert(name.clone());
        }
    }
    field_names.insert("[]".to_string());
    field_names.insert("?".to_string());
    for (i, name) in field_names.into_iter().enumerate() {
        layouts.field_ids.insert(name, i as i64 + 1);
    }

    // String class metadata is needed for --strings.
    let string_class = load_names
        .iter()
        .find(|(_, name)| name.as_str() == "java/lang/String")
        .map(|(id, _)| *id);
    let string_value_field = string_class.and_then(|cid| {
        layouts
            .get(cid)
            .iter()
            .find(|(name, ty, _)| {
                name == "value" && matches!(ty, FieldType::ObjectId)
            })
            .map(|(_, _, off)| *off)
    });

    // ---- open database ----------------------------------------------------
    if std::path::Path::new(&db_path).exists() {
        std::fs::remove_file(&db_path)
            .with_context(|| format!("removing existing {db_path}"))?;
    }
    let conn = Connection::open(&db_path).with_context(|| format!("opening {db_path}"))?;
    conn.execute_batch(
        "
        PRAGMA journal_mode = OFF;
        PRAGMA synchronous = OFF;
        PRAGMA temp_store = FILE;
        PRAGMA cache_size = -262144;
        PRAGMA locking_mode = EXCLUSIVE;
        PRAGMA page_size = 8192;

        CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
        CREATE TABLE classes(
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            super_id INTEGER,
            loader_id INTEGER,
            instance_size INTEGER NOT NULL,
            is_array INTEGER NOT NULL
        );
        CREATE TABLE class_fields(
            class_id INTEGER NOT NULL,
            ordinal INTEGER NOT NULL,
            name TEXT NOT NULL,
            type TEXT NOT NULL,
            PRIMARY KEY(class_id, ordinal)
        ) WITHOUT ROWID;
        CREATE TABLE fields(
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL UNIQUE
        );
        CREATE TABLE objects(
            id INTEGER PRIMARY KEY,
            kind TEXT NOT NULL,
            class_id INTEGER,
            class_name TEXT NOT NULL,
            array_len INTEGER,
            shallow_size INTEGER NOT NULL
        );
        CREATE TABLE gc_roots(
            object_id INTEGER NOT NULL,
            kind TEXT NOT NULL
        );
        ",
    )?;

    if export_refs {
        conn.execute_batch(
            "CREATE TABLE refs(src_id INTEGER NOT NULL, field_id INTEGER NOT NULL, dst_id INTEGER NOT NULL);",
        )?;
    }
    if export_strings {
        conn.execute_batch(
            "CREATE TABLE char_text(id INTEGER PRIMARY KEY, text TEXT NOT NULL);
             CREATE TABLE string_values(string_id INTEGER PRIMARY KEY, char_id INTEGER NOT NULL);",
        )?;
    }
    conn.execute(
        "INSERT INTO meta(key, value) VALUES ('hprof_header', ?1)",
        params![header_label],
    )?;
    conn.execute(
        "INSERT INTO meta(key, value) VALUES ('id_size', ?1)",
        params![id_size.to_string()],
    )?;

    {
        let tx = conn.unchecked_transaction()?;
        {
            let mut stmt_f = tx.prepare("INSERT INTO fields(id, name) VALUES (?1, ?2)")?;
            let mut names: Vec<(&String, &i64)> = layouts.field_ids.iter().collect();
            names.sort_by_key(|(_, id)| **id);
            for (name, id) in names {
                stmt_f.execute(params![id, name])?;
            }
        }
        {
            let mut stmt_c = tx.prepare(
                "INSERT INTO classes(id, name, super_id, loader_id, instance_size, is_array)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            let mut stmt_f = tx.prepare(
                "INSERT INTO class_fields(class_id, ordinal, name, type) VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (id, info) in &classes {
                let name = load_names
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| format!("<class 0x{id:x}>"));
                let is_array = name.starts_with('[') || name.ends_with("[]");
                stmt_c.execute(params![
                    *id as i64,
                    name,
                    (info.super_id != 0).then_some(info.super_id as i64),
                    (info.loader_id != 0).then_some(info.loader_id as i64),
                    info.instance_size,
                    is_array as i64,
                ])?;
                for (ordinal, (fname, ftype)) in info.fields.iter().enumerate() {
                    stmt_f.execute(params![
                        *id as i64,
                        ordinal as i64,
                        fname,
                        ftype.java_type_name(),
                    ])?;
                }
            }
        }
        tx.commit()?;
    }
    eprintln!("metadata written in {:.1}s", started.elapsed().as_secs_f64());

    // ---- pass 3: objects / references ------------------------------------
    let mut pending = Pending::default();
    let mut seen_objects = 0usize;
    let mut seen_refs = 0usize;
    let mut last_report = Instant::now();
    let mut limit_hit = false;

    for record in hprof.records_iter() {
        let Ok(record) = record else { continue };
        let Some(Ok(seg)) = record.as_heap_dump_segment() else {
            continue;
        };
        for sub in seg.sub_records() {
            let sub = match sub {
                Ok(s) => s,
                Err(_) => break,
            };
            match sub {
                SubRecord::Instance(i) => {
                    if limit_objects.is_some_and(|n| seen_objects >= n) {
                        limit_hit = true;
                        break;
                    }
                    let obj_id = i.obj_id().id();
                    if obj_id == 0 {
                        continue;
                    }
                    let class_id = i.class_obj_id().id();
                    let class_name = load_names
                        .get(&class_id)
                        .cloned()
                        .unwrap_or_else(|| format!("<class 0x{class_id:x}>"));
                    let fields = i.fields();
                    let layout = layouts.get(class_id);
                    let shallow: usize = layout
                        .iter()
                        .map(|(_, ty, _)| field_size(*ty, id_size))
                        .sum();
                    let shallow = if shallow == 0 {
                        classes.get(&class_id).map(|c| c.instance_size as usize).unwrap_or(0)
                    } else {
                        shallow
                    };
                    pending.objects.push((
                        obj_id as i64,
                        "instance",
                        Some(class_id as i64),
                        class_name,
                        0,
                        shallow as i64,
                    ));
                    if export_refs {
                        for (fname, ty, off) in layout {
                            if !matches!(ty, FieldType::ObjectId) {
                                continue;
                            }
                            let Some(dst) = read_id(fields, *off, id_size) else {
                                continue;
                            };
                            if dst != 0 {
                                pending
                                    .refs
                                    .push((obj_id as i64, layouts.field_id(fname), dst as i64));
                            }
                        }
                    }
                    if export_strings && Some(class_id) == string_class {
                        if let Some(off) = string_value_field {
                            if let Some(char_id) = read_id(fields, off, id_size) {
                                if char_id != 0 {
                                    pending
                                        .string_values
                                        .push((obj_id as i64, char_id as i64));
                                }
                            }
                        }
                    }
                    seen_objects += 1;
                }
                SubRecord::ObjectArray(a) => {
                    if limit_objects.is_some_and(|n| seen_objects >= n) {
                        limit_hit = true;
                        break;
                    }
                    let obj_id = a.obj_id().id();
                    if obj_id == 0 {
                        continue;
                    }
                    let class_id = a.array_class_obj_id().id();
                    let class_name = load_names
                        .get(&class_id)
                        .cloned()
                        .unwrap_or_else(|| "object[]".to_string());
                    let len = a.num_elements() as i64;
                    pending.objects.push((
                        obj_id as i64,
                        "object_array",
                        Some(class_id as i64),
                        class_name,
                        len,
                        len * id_size as i64,
                    ));
                    if export_refs {
                        let fid = layouts.field_id("[]");
                        for elem in a.elements(hprof.header().id_size()).flatten() {
                            if let Some(dst) = elem {
                                if dst.id() != 0 {
                                    pending.refs.push((obj_id as i64, fid, dst.id() as i64));
                                }
                            }
                        }
                    }
                    seen_objects += 1;
                }
                SubRecord::PrimitiveArray(a) => {
                    if limit_objects.is_some_and(|n| seen_objects >= n) {
                        limit_hit = true;
                        break;
                    }
                    let obj_id = a.obj_id().id();
                    if obj_id == 0 {
                        continue;
                    }
                    let ty = a.primitive_type();
                    let class_name = format!("{}[]", ty.java_type_name());
                    let len = a.num_elements() as i64;
                    let shallow = len * primitive_size(ty) as i64;
                    pending.objects.push((
                        obj_id as i64,
                        "primitive_array",
                        None,
                        class_name,
                        len,
                        shallow,
                    ));
                    if export_strings && ty == PrimitiveArrayType::Char {
                        let text = decode_chars(a.contents());
                        pending.text_bytes += text.len();
                        pending.char_text.push((obj_id as i64, text));
                    }
                    seen_objects += 1;
                }
                sub => {
                    if let Some((obj_id, kind)) = gc_root(&sub) {
                        if obj_id != 0 {
                            pending.roots.push((obj_id as i64, kind));
                        }
                    }
                }
            }

            if pending.objects.len() >= OBJECT_BATCH
                || pending.refs.len() >= REF_BATCH
                || pending.text_bytes >= TEXT_BATCH_BYTES
            {
                let (_, r, t) = flush(&conn, &mut pending, export_refs, export_strings)?;
                seen_refs += r;
                if last_report.elapsed().as_secs() >= 10 {
                    eprintln!(
                        "  {:.1}s: objects={seen_objects} refs={seen_refs} chars={t} db={:.1} MB",
                        started.elapsed().as_secs_f64(),
                        std::fs::metadata(&db_path)
                            .map(|m| m.len() as f64 / 1e6)
                            .unwrap_or(0.0)
                    );
                    last_report = Instant::now();
                }
            }
        }
        if limit_hit {
            break;
        }
    }
    let (_, r, _) = flush(&conn, &mut pending, export_refs, export_strings)?;
    seen_refs += r;
    if limit_hit {
        eprintln!("WARNING: --limit reached; database is a partial sample");
    }
    eprintln!(
        "objects={seen_objects} refs={seen_refs} exported in {:.1}s",
        started.elapsed().as_secs_f64()
    );

    // ---- indexes / views --------------------------------------------------
    eprintln!("building indexes (this can take a while)...");
    conn.execute_batch(
        "
        CREATE INDEX objects_class_name_idx ON objects(class_name);
        CREATE INDEX objects_kind_idx ON objects(kind);
        CREATE INDEX gc_roots_object_idx ON gc_roots(object_id);
        ",
    )?;
    if export_refs {
        conn.execute_batch(
            "
            CREATE INDEX refs_src_idx ON refs(src_id);
            CREATE INDEX refs_dst_idx ON refs(dst_id);
            ",
        )?;
    }
    if export_strings {
        conn.execute_batch(
            "
            CREATE TABLE strings(object_id INTEGER PRIMARY KEY, value TEXT NOT NULL);
            INSERT INTO strings(object_id, value)
                SELECT s.string_id, c.text
                FROM string_values s JOIN char_text c ON c.id = s.char_id;
            DROP TABLE string_values;
            DROP TABLE char_text;
            ",
        )?;
    }

    let count = |sql: &str| -> Result<i64> {
        Ok(conn.query_row(sql, [], |row| row.get(0))?)
    };
    let meta = [
        ("objects", count("SELECT count(*) FROM objects")?),
        ("classes", count("SELECT count(*) FROM classes")?),
        ("refs", if export_refs { count("SELECT count(*) FROM refs")? } else { 0 }),
        (
            "strings",
            if export_strings { count("SELECT count(*) FROM strings")? } else { 0 },
        ),
        ("gc_roots", count("SELECT count(*) FROM gc_roots")?),
    ];
    {
        let tx = conn.unchecked_transaction()?;
        for (key, value) in meta {
            tx.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
                params![key, value.to_string()],
            )?;
        }
        tx.commit()?;
    }
    conn.execute_batch("PRAGMA optimize;")?;

    let db_size = std::fs::metadata(&db_path)
        .map(|m| m.len() as f64 / 1e9)
        .unwrap_or(0.0);
    eprintln!(
        "done: {db_path} ({db_size:.2} GB) in {:.1}s",
        started.elapsed().as_secs_f64()
    );
    println!(
        "wrote {db_path}: objects={} refs={} strings={} roots={} size={db_size:.2} GB",
        meta[0].1, meta[2].1, meta[3].1, meta[4].1
    );
    Ok(())
}

fn flush(
    conn: &Connection,
    pending: &mut Pending,
    export_refs: bool,
    _export_strings: bool,
) -> Result<(usize, usize, usize)> {
    let object_count = pending.objects.len();
    let ref_count = pending.refs.len();
    let text_count = pending.char_text.len();
    if object_count == 0 && ref_count == 0 && text_count == 0 && pending.roots.is_empty() {
        return Ok((0, 0, 0));
    }
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO objects(id, kind, class_id, class_name, array_len, shallow_size)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for row in &pending.objects {
            stmt.execute(params![row.0, row.1, row.2, row.3, row.4, row.5])?;
        }
    }
    if export_refs && !pending.refs.is_empty() {
        let mut stmt = tx.prepare("INSERT INTO refs(src_id, field_id, dst_id) VALUES (?1, ?2, ?3)")?;
        for row in &pending.refs {
            stmt.execute(params![row.0, row.1, row.2])?;
        }
    }
    if !pending.char_text.is_empty() {
        let mut stmt = tx.prepare("INSERT INTO char_text(id, text) VALUES (?1, ?2)")?;
        for row in &pending.char_text {
            stmt.execute(params![row.0, row.1])?;
        }
    }
    if !pending.string_values.is_empty() {
        let mut stmt =
            tx.prepare("INSERT INTO string_values(string_id, char_id) VALUES (?1, ?2)")?;
        for row in &pending.string_values {
            stmt.execute(params![row.0, row.1])?;
        }
    }
    if !pending.roots.is_empty() {
        let mut stmt = tx.prepare("INSERT INTO gc_roots(object_id, kind) VALUES (?1, ?2)")?;
        for row in &pending.roots {
            stmt.execute(params![row.0, row.1])?;
        }
    }
    tx.commit()?;
    pending.objects.clear();
    pending.refs.clear();
    pending.char_text.clear();
    pending.string_values.clear();
    pending.roots.clear();
    pending.text_bytes = 0;
    Ok((object_count, ref_count, text_count))
}

fn gc_root(sub: &SubRecord<'_>) -> Option<(u64, &'static str)> {
    use SubRecord::*;
    Some(match sub {
        GcRootUnknown(r) => (r.obj_id().id(), "unknown"),
        GcRootThreadObj(r) => (r.thread_obj_id()?.id(), "thread_obj"),
        GcRootJniGlobal(r) => (r.obj_id().id(), "jni_global"),
        GcRootJniLocalRef(r) => (r.obj_id().id(), "jni_local"),
        GcRootJavaStackFrame(r) => (r.obj_id().id(), "java_stack_frame"),
        GcRootNativeStack(r) => (r.obj_id().id(), "native_stack"),
        GcRootSystemClass(r) => (r.obj_id().id(), "system_class"),
        GcRootThreadBlock(r) => (r.obj_id().id(), "thread_block"),
        GcRootBusyMonitor(r) => (r.obj_id().id(), "busy_monitor"),
        GcRootInternedString(r) => (r.obj_id().id(), "interned_string"),
        GcRootFinalizing(r) => (r.obj_id().id(), "finalizing"),
        GcRootDebugger(r) => (r.obj_id().id(), "debugger"),
        GcRootReferenceCleanup(r) => (r.obj_id().id(), "reference_cleanup"),
        GcRootVmInternal(r) => (r.obj_id().id(), "vm_internal"),
        GcRootJniMonitor(r) => (r.obj_id().id(), "jni_monitor"),
        GcRootUnreachable(r) => (r.obj_id().id(), "unreachable"),
        _ => return None,
    })
}
