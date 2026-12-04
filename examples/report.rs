//! Non-interactive report using the same HeapLens engine as the TUI.
//!
//! Usage:
//!   cargo run --release --example report -- oom.hprof            # full analysis (memory)
//!   cargo run --release --example report -- --disk oom.hprof     # disk-backed graph
//!   cargo run --release --example report -- --phase1-only oom.hprof
//!   cargo run --release --example report -- --quick oom.hprof    # lowest memory
//!
//! `--quick` performs a streaming shallow scan: summary and class histogram
//! only, no object index, references or dominators.

use hprof_analyzer::{
    indexed::{
        analysis::{IndexedAnalysisState, Phase1AnalysisState},
        parse::parse_indexed_phase1,
        storage::{load_structure, StorageMode, StorageOptions},
        types::HeapAnalysis,
    },
    quick_scan::{scan_shallow, ShallowScan},
    HprofLoader,
};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

fn mb(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Full,
    Disk,
    Phase1,
    Quick,
}

fn main() -> anyhow::Result<()> {
    let mut path = "oom.hprof".to_string();
    let mut mode = Mode::Full;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--memory" => mode = Mode::Full,
            "--disk" => mode = Mode::Disk,
            "--phase1-only" => mode = Mode::Phase1,
            "--quick" => mode = Mode::Quick,
            other => path = other.to_string(),
        }
    }
    let t0 = Instant::now();

    let loader = HprofLoader::new(path.clone().into());
    let mmap = Arc::new(loader.map_file()?);
    eprintln!("mapped {} ({:.1} MB)", path, mb(mmap.len() as u64));

    if mode == Mode::Quick {
        eprintln!("Quick scan: shallow summary + histogram only…");
        let scan = scan_shallow(&mmap[..])?;
        eprintln!("Quick scan done in {:.1}s", t0.elapsed().as_secs_f64());
        return report_shallow(&scan);
    }

    if mode == Mode::Phase1 {
        eprintln!("Phase 1 only: nodes + histogram + waste (no retained sizes)…");
        let (p1, _) = parse_indexed_phase1(&mmap[..])?;
        eprintln!("Phase 1 done in {:.1}s", t0.elapsed().as_secs_f64());
        let state = Phase1AnalysisState::new(p1);
        return report(&state);
    }

    let cache_dir = std::env::var_os("HEAPLENS_CACHE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp/opencode/heaplens-cache"));
    let options = StorageOptions {
        mode: if mode == Mode::Disk {
            StorageMode::Disk
        } else {
            StorageMode::Memory
        },
        cache_dir: Some(cache_dir),
        edge_buffer_bytes: 64 * 1024 * 1024,
    };
    eprintln!("storage mode: {}", options.mode.name());

    let t = Instant::now();
    let (p1, p2, storage) = load_structure(mmap.clone(), &options, &AtomicBool::new(false))?;
    eprintln!(
        "Structure loaded in {:.1}s (mode={}, cache={})",
        t.elapsed().as_secs_f64(),
        storage.mode,
        storage.cache_status
    );

    let state = IndexedAnalysisState::from_phases(p1, p2)?;
    eprintln!("State built. Total {:.1}s", t0.elapsed().as_secs_f64());
    report(&state)
}

fn report_shallow(scan: &ShallowScan) -> anyhow::Result<()> {
    let s = &scan.summary;
    println!("\n===== HEAP SUMMARY (shallow scan) =====");
    println!("HPROF version      : {}", s.hprof_version);
    println!("Heap types         : {:?}", s.heap_types);
    println!(
        "Total heap size    : {:.2} MB ({} bytes)",
        mb(s.total_heap_size),
        s.total_heap_size
    );
    println!(
        "Reachable heap size: {} (requires full analysis)",
        s.reachable_heap_size
            .map(|v| format!("{:.2} MB", mb(v)))
            .unwrap_or_else(|| "not calculated".to_string())
    );
    println!("Instances          : {}", s.total_instances);
    println!("Arrays             : {}", s.total_arrays);
    println!("Declared classes   : {}", s.declared_classes);
    println!("GC roots           : {}", s.total_gc_roots);

    println!("\n===== TOP CLASSES BY SHALLOW SIZE =====");
    let mut hist: Vec<_> = scan.class_histogram.iter().collect();
    hist.sort_by(|a, b| b.shallow_size.cmp(&a.shallow_size));
    for (i, e) in hist.iter().take(40).enumerate() {
        println!(
            "{:>3}. {:>10.2} MB  {:>10} inst  {}",
            i + 1,
            mb(e.shallow_size),
            e.instance_count,
            e.class_name
        );
    }
    Ok(())
}

fn report(state: &dyn HeapAnalysis) -> anyhow::Result<()> {
    let s = state.get_summary();
    println!("\n===== HEAP SUMMARY =====");
    println!("HPROF version      : {}", s.hprof_version);
    println!("Heap types         : {:?}", s.heap_types);
    println!("Total heap size    : {:.2} MB ({} bytes)", mb(s.total_heap_size), s.total_heap_size);
    println!("Reachable heap size: {:.2} MB ({} bytes)", mb(s.reachable_heap_size), s.reachable_heap_size);
    println!("Instances          : {}", s.total_instances);
    println!("Arrays             : {}", s.total_arrays);
    println!("Classes            : {}", s.total_classes);
    println!("GC roots           : {}", s.total_gc_roots);

    println!("\n===== TOP CLASSES BY RETAINED SIZE =====");
    let hist = state.get_class_histogram();
    for (i, e) in hist.iter().take(30).enumerate() {
        println!(
            "{:>3}. {:>10.2} MB  {:>9} inst  shallow {:>9.2} MB  {}",
            i + 1,
            mb(e.retained_size),
            e.instance_count,
            mb(e.shallow_size),
            e.class_name
        );
    }

    println!("\n===== TOP CLASSES BY SHALLOW SIZE =====");
    let mut by_shallow: Vec<_> = hist.iter().collect();
    by_shallow.sort_by(|a, b| b.shallow_size.cmp(&a.shallow_size));
    for (i, e) in by_shallow.iter().take(20).enumerate() {
        println!(
            "{:>3}. {:>10.2} MB  {:>9} inst  {}",
            i + 1,
            mb(e.shallow_size),
            e.instance_count,
            e.class_name
        );
    }

    println!("\n===== CLASS-LEVEL LEAK SUSPECTS =====");
    for (i, l) in state.get_leak_suspects().iter().take(20).enumerate() {
        println!(
            "{:>3}. {:>10.2} MB  {:>5.1}%  0x{:x}  {}\n     {}",
            i + 1,
            mb(l.retained_size),
            l.retained_percentage,
            l.object_id,
            l.class_name,
            l.description
        );
    }

    println!("\n===== OBJECT-LEVEL LEAK SUSPECTS =====");
    for (i, l) in state.get_object_leak_suspects().iter().take(30).enumerate() {
        println!(
            "{:>3}. {:>10.2} MB  {:>5.1}%  0x{:x}  {}",
            i + 1,
            mb(l.retained_size),
            l.retained_percentage,
            l.object_id,
            l.class_name
        );
    }

    println!("\n===== TOP OBJECTS (retained, via dominator tree) =====");
    for (i, o) in state.get_top_layers(3, 25).iter().enumerate() {
        println!(
            "{:>3}. {:>10.2} MB  shallow {:>8.2} MB  {:>8}  0x{:x}  {}",
            i + 1,
            mb(o.retained_size),
            mb(o.shallow_size),
            o.node_type,
            o.object_id,
            o.class_name
        );
    }

    println!("\n===== WASTE =====");
    let w = state.get_waste_analysis();
    println!(
        "Total waste: {:.2} MB ({:.1}% of heap)",
        mb(w.total_wasted_bytes),
        w.waste_percentage
    );
    println!(
        "  duplicate strings : {:.2} MB\n  empty collections : {:.2} MB\n  over-allocated    : {:.2} MB\n  boxed primitives  : {:.2} MB",
        mb(w.duplicate_string_wasted_bytes),
        mb(w.empty_collection_wasted_bytes),
        mb(w.over_allocated_wasted_bytes),
        mb(w.boxed_primitive_wasted_bytes)
    );

    println!("\n-- Top duplicate strings --");
    for g in w.duplicate_strings.iter().take(10) {
        println!(
            "{:>10.2} MB wasted  x{:<7} {:?}",
            mb(g.wasted_bytes),
            g.count,
            &g.preview[..g.preview.len().min(90)]
        );
    }
    println!("\n-- Top empty collections --");
    for g in w.empty_collections.iter().take(10) {
        println!("{:>10.2} MB  x{:<8} {}", mb(g.wasted_bytes), g.count, g.class_name);
    }
    println!("\n-- Top over-allocated collections --");
    for g in w.over_allocated_collections.iter().take(10) {
        println!(
            "{:>10.2} MB  x{:<8} fill {:>5.1}%  {}",
            mb(g.wasted_bytes),
            g.count,
            g.avg_fill_ratio,
            g.class_name
        );
    }
    println!("\n-- Top boxed primitives --");
    for g in w.boxed_primitives.iter().take(10) {
        println!("{:>10.2} MB  x{:<8} {}", mb(g.wasted_bytes), g.count, g.class_name);
    }

    Ok(())
}
