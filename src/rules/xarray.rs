use std::sync::LazyLock;
use streaming_iterator::StreamingIterator;
use tree_sitter::{Query, QueryCursor};

use crate::{
    bindings::Origin,
    config::Config,
    diagnostic::{Diagnostic, RuleMeta, Severity},
    parser,
    parser::{
        ParsedFile, call_is_from, call_module, has_keyword_arg, is_inside_loop,
        keyword_arg_present_or_unknown, keyword_arg_value_node, node_text, position,
    },
};

use super::chunks::{ChunkVerdict, classify_chunk_spec};
use super::{RuleSet, is_netcdf_xarray_open};

pub struct XarrayRules;

const QUERY_SRC: &str = include_str!("../../queries/xarray.scm");

/// Attribute names XR003 treats as a Dataset/DataArray dimension.
///
/// The rule used to fire for *any* attribute iterated in a `for` loop, so
/// ordinary code like `for f in self.files:` was reported as a dimension loop.
/// Restricting to a dimension vocabulary keeps the true positives (`for t in
/// ds.time:`) and drops the noise.
const DIMENSION_NAMES: &[&str] = &[
    "time",
    "lat",
    "latitude",
    "lon",
    "longitude",
    "level",
    "lev",
    "depth",
    "height",
    "plev",
    "x",
    "y",
    "z",
    "member",
    "ensemble",
    "realization",
    "band",
    "channel",
    "dims",
    "coords",
    "variables",
    "data_vars",
    "indexes",
];

/// Compiled once per process and shared across all rayon workers.
/// `Query` is `Send + Sync`; only the `QueryCursor` needs to be per-call.
/// A compilation failure is a bug in xray itself, so we fail loudly.
static QUERY: LazyLock<Query> = LazyLock::new(|| {
    Query::new(&tree_sitter_python::LANGUAGE.into(), QUERY_SRC)
        .unwrap_or_else(|e| panic!("xray: BUG — failed to compile xarray query: {e}"))
});

impl RuleSet for XarrayRules {
    fn meta() -> Vec<RuleMeta> {
        vec![
            RuleMeta {
                id: "XR001",
                name: "open-dataset-without-chunks",
                severity: Severity::Warning,
                description: "open_dataset uses lazy indexing without Dask chunks — consider chunking for large reads",
            },
            RuleMeta {
                id: "XR002",
                name: "values-access-on-dataarray",
                severity: Severity::Warning,
                description: ".values accessed on a DataArray — materialises the full array and drops coordinates",
            },
            RuleMeta {
                id: "XR003",
                name: "loop-over-dimension",
                severity: Severity::Hint,
                description: "for-loop iterating over a Dataset/DataArray attribute — prefer vectorised operations",
            },
            RuleMeta {
                id: "XR004",
                name: "sel-with-float",
                severity: Severity::Warning,
                description: ".sel() called with a float literal — use method='nearest' or tolerance= to avoid silent misses",
            },
            RuleMeta {
                id: "XR005",
                name: "compute-in-loop",
                severity: Severity::Error,
                description: ".compute() called inside a for loop — triggers the full dask graph on every iteration",
            },
            RuleMeta {
                id: "XR006",
                name: "to-array-without-dim",
                severity: Severity::Warning,
                description: ".to_array()/.to_dataarray() called without dim= — creates an unnamed 'variable' concat dimension",
            },
            RuleMeta {
                id: "XR007",
                name: "concat-in-loop",
                severity: Severity::Error,
                description: "xr.concat called inside a for loop — O(n²) intermediate copies; collect then concat once",
            },
            RuleMeta {
                id: "XR008",
                name: "open-mfdataset-without-parallel",
                severity: Severity::Warning,
                description: "open_mfdataset uses serial open and preprocessing by default — benchmark parallel=True for large collections",
            },
            RuleMeta {
                id: "XR009",
                name: "apply-ufunc-dask-allowed",
                severity: Severity::Warning,
                description: "Retired: dask='allowed' is valid for functions that support Dask arrays",
            },
            RuleMeta {
                id: "XR010",
                name: "merge-in-loop",
                severity: Severity::Warning,
                description: "xr.merge called inside a for loop — O(n²) cost; collect datasets then merge once",
            },
            RuleMeta {
                id: "XR011",
                name: "to-netcdf-without-encoding",
                severity: Severity::Hint,
                description: "to_netcdf() called without encoding= — data written as float64 with no compression",
            },
            RuleMeta {
                id: "XR012",
                name: "pathological-chunk-size",
                severity: Severity::Warning,
                description: "A literal chunk length of 1 (or a trivially small literal chunk) in chunks= / .chunk() — millions of tiny tasks",
            },
        ]
    }

    fn check(file: &ParsedFile, path: &str, config: &Config) -> Vec<Diagnostic> {
        let mut diags = Vec::new();
        let source = file.source.as_bytes();
        let query = &*QUERY;

        let mut cursor = QueryCursor::new();
        let root = file.tree.root_node();

        // `.sel(lat=-33.5, lon=150.2)` matches the XR004 pattern once per float
        // argument; the diagnostic is about the call, so report it once.
        let mut reported_sel_calls: std::collections::HashSet<usize> =
            std::collections::HashSet::new();

        let mut matches = cursor.matches(query, root, source);
        while let Some(m) = matches.next() {
            let pattern = m.pattern_index;
            // Patterns are 0-indexed in the order they appear in the .scm file
            match pattern {
                // XR001 — open_dataset without chunks
                0 if !config.is_disabled("XR001") => {
                    if let Some(call_node) = query
                        .capture_index_for_name("xr_open_call")
                        .and_then(|i| m.nodes_for_capture_index(i).next())
                    {
                        if !call_is_from(call_node, source, &file.imports, "xarray")
                            || keyword_arg_present_or_unknown(call_node, source, "chunks")
                        {
                            continue;
                        }
                        let (line, col) = position(&call_node);
                        diags.push(
                            Diagnostic::new(
                                "XR001",
                                Severity::Warning,
                                path,
                                line,
                                col,
                                "`open_dataset()` uses lazy indexing without Dask chunks — accessing large variables can load them into memory",
                            )
                            .with_suggestion("For large out-of-core reads, consider `chunks='auto'` or a chunk layout suited to storage and access. Keep `chunks=None` for small datasets, workflows that slice before reading, or code that needs NumPy arrays or runs without Dask.")
                            .with_url("https://docs.xarray.dev/en/stable/generated/xarray.open_dataset.html"),
                        );
                    }
                }

                // XR002 — .values access
                // Guard: skip `dict.values()` style method calls — those are the function
                // of a call node, not a bare property access on a DataArray.
                1 if !config.is_disabled("XR002") => {
                    if let Some(node) = query
                        .capture_index_for_name("xr_values_access")
                        .and_then(|i| m.nodes_for_capture_index(i).next())
                    {
                        // Determine if this attribute is being *called* (e.g. d.values())
                        // by checking whether the attribute node is the `function` child
                        // of a `call` parent — if so it's a method, not a property.
                        let is_method_call = node
                            .parent()
                            .filter(|p| p.kind() == "call")
                            .and_then(|p| p.child_by_field_name("function"))
                            .map(|f| f.id() == node.id())
                            .unwrap_or(false);

                        // Receiver check: `.values` is a genuine problem on an
                        // xarray object, but `df.values` is the documented pandas
                        // idiom and a dict's `.values` is unrelated. Stay silent
                        // only when the receiver is *provably* something else —
                        // an unknown receiver (a function parameter, say) keeps
                        // the original behaviour rather than going quiet.
                        let receiver_is_other = query
                            .capture_index_for_name("xr_values_obj")
                            .and_then(|i| m.nodes_for_capture_index(i).next())
                            .and_then(|obj| file.bindings.origin_of(obj, source, &file.imports))
                            .is_some_and(|o| {
                                matches!(o, Origin::Pandas | Origin::Numpy | Origin::Plain)
                            });

                        if !is_method_call && !receiver_is_other {
                            let (line, col) = position(&node);
                            let severity = if config.xarray.values_access_is_error {
                                Severity::Error
                            } else {
                                Severity::Warning
                            };
                            diags.push(
                                Diagnostic::new(
                                    "XR002",
                                    severity,
                                    path,
                                    line,
                                    col,
                                    "`.values` materialises the full array and discards all coordinate metadata",
                                )
                                .with_suggestion("Use `.to_numpy()` (explicit) or `.data` (keeps dask arrays lazy)")
                                .with_url("https://docs.xarray.dev/en/stable/generated/xarray.DataArray.to_numpy.html"),
                            );
                        }
                    }
                }

                // XR003 — loop over dimension
                2 if !config.is_disabled("XR003") => {
                    if let Some(iter_node) = query
                        .capture_index_for_name("xr_loop_iter")
                        .and_then(|i| m.nodes_for_capture_index(i).next())
                    {
                        let dim = query
                            .capture_index_for_name("xr_loop_dim")
                            .and_then(|i| m.nodes_for_capture_index(i).next())
                            .map(|n| node_text(&n, source))
                            .unwrap_or("dimension");
                        if !DIMENSION_NAMES.contains(&dim) {
                            continue;
                        }
                        let (line, col) = position(&iter_node);
                        diags.push(
                            Diagnostic::new(
                                "XR003",
                                Severity::Hint,
                                path,
                                line,
                                col,
                                format!("Iterating over `.{dim}` in a Python loop — consider `.map()`, `.apply_ufunc()`, or vectorised indexing"),
                            )
                            .with_suggestion(format!(
                                "Use `ds.isel({dim}=slice(...))` or `xr.apply_ufunc` for vectorised operations"
                            ))
                            .with_url("https://docs.xarray.dev/en/stable/user-guide/computation.html"),
                        );
                    }
                }

                // XR004 — .sel() with float
                3 if !config.is_disabled("XR004") => {
                    if let Some(node) = query
                        .capture_index_for_name("xr_sel_call")
                        .and_then(|i| m.nodes_for_capture_index(i).next())
                    {
                        // Suppress when method= or tolerance= is provided
                        if has_keyword_arg(node, source, "method")
                            || has_keyword_arg(node, source, "tolerance")
                            || parser::has_dictionary_splat(node)
                        {
                            continue;
                        }
                        if !reported_sel_calls.insert(node.id()) {
                            continue;
                        }
                        let (line, col) = position(&node);
                        diags.push(
                            Diagnostic::new(
                                "XR004",
                                Severity::Warning,
                                path,
                                line,
                                col,
                                "`.sel()` called with a float literal — floating-point coordinate comparison may silently return no data",
                            )
                            .with_suggestion("Add `method='nearest'` or `tolerance=1e-6` to handle float imprecision")
                            .with_url("https://docs.xarray.dev/en/stable/generated/xarray.Dataset.sel.html"),
                        );
                    }
                }

                // XR005 — .compute() in loop
                4 if !config.is_disabled("XR005") => {
                    if let Some(node) = query
                        .capture_index_for_name("xr_compute_call")
                        .and_then(|i| m.nodes_for_capture_index(i).next())
                    {
                        if !is_inside_loop(node) {
                            continue;
                        }
                        let (line, col) = position(&node);
                        diags.push(
                            Diagnostic::new(
                                "XR005",
                                Severity::Error,
                                path,
                                line,
                                col,
                                "`.compute()` called inside a for loop — the full dask task graph is rebuilt and executed on every iteration",
                            )
                            .with_suggestion("Call `.persist()` before the loop, or restructure using `xr.apply_ufunc` / dask.delayed")
                            .with_url("https://docs.dask.org/en/stable/best-practices.html#avoid-calling-compute-repeatedly"),
                        );
                    }
                }

                // XR006 — .to_array() / .to_dataarray() without dim=
                5 if !config.is_disabled("XR006") => {
                    if let Some(call_node) = query
                        .capture_index_for_name("xr_to_array_call")
                        .and_then(|i| m.nodes_for_capture_index(i).next())
                    {
                        if keyword_arg_present_or_unknown(call_node, source, "dim") {
                            continue;
                        }
                        let (line, col) = position(&call_node);
                        let method = query
                            .capture_index_for_name("xr_to_array_attr")
                            .and_then(|i| m.nodes_for_capture_index(i).next())
                            .map(|n| node_text(&n, source))
                            .unwrap_or("to_array");
                        diags.push(
                            Diagnostic::new(
                                "XR006",
                                Severity::Warning,
                                path,
                                line,
                                col,
                                format!("`.{method}()` called without `dim=` — creates an unnamed 'variable' dimension, making downstream indexing fragile"),
                            )
                            .with_suggestion("Add `dim='variable'` (or a descriptive name) to make the new dimension explicit")
                            .with_fix_hint(format!(".{method}(dim=\"variable\")"))
                            .with_url("https://docs.xarray.dev/en/stable/generated/xarray.Dataset.to_array.html"),
                        );
                    }
                }

                // XR007 — xr.concat in a for loop
                6 if !config.is_disabled("XR007") => {
                    if let Some(node) = query
                        .capture_index_for_name("xr_concat_call")
                        .and_then(|i| m.nodes_for_capture_index(i).next())
                    {
                        // `pd.concat(...)` and `df.concat(...)` are not xarray;
                        // NP002 owns the pandas/numpy case.
                        if !call_is_from(node, source, &file.imports, "xarray") {
                            continue;
                        }
                        if !is_inside_loop(node) {
                            continue;
                        }
                        let (line, col) = position(&node);
                        diags.push(
                            Diagnostic::new(
                                "XR007",
                                Severity::Error,
                                path,
                                line,
                                col,
                                "`xr.concat()` inside a for loop creates O(n²) intermediate copies",
                            )
                            .with_suggestion("Collect DataArrays/Datasets in a list, then call `xr.concat(items, dim=...)` once outside the loop")
                            .with_url("https://docs.xarray.dev/en/stable/generated/xarray.concat.html"),
                        );
                    }
                }

                // XR008 — open_mfdataset uses the default serial open
                7 if !config.is_disabled("XR008") => {
                    if let Some(call_node) = query
                        .capture_index_for_name("xr_mfdataset_call")
                        .and_then(|i| m.nodes_for_capture_index(i).next())
                    {
                        if !call_is_from(call_node, source, &file.imports, "xarray")
                            || keyword_arg_present_or_unknown(call_node, source, "parallel")
                            || mfdataset_may_pass_parallel_positionally(call_node)
                        {
                            continue;
                        }
                        // dask_setup documents the opposite topology for
                        // NetCDF/HDF5: its `io` mode is one threaded worker,
                        // and concurrent metadata reads contend on the
                        // backend's process-wide lock. DK011 explains the
                        // mismatch, so avoid conflicting advice.
                        if file.imports.dask_setup_uses_io()
                            && is_netcdf_xarray_open(call_node, source, &file.imports)
                        {
                            continue;
                        }
                        let (line, col) = position(&call_node);
                        diags.push(
                            Diagnostic::new(
                                "XR008",
                                Severity::Warning,
                                path,
                                line,
                                col,
                                "`open_mfdataset()` opens files and runs preprocessing serially by default",
                            )
                            .with_suggestion("For many files, benchmark `parallel=True` with your backend and scheduler. Keep serial opening if preprocessing relies on being run in sequence or concurrency does not help.")
                            .with_url("https://docs.xarray.dev/en/stable/generated/xarray.open_mfdataset.html"),
                        );
                    }
                }

                // XR010 — xr.merge in a for loop
                8 if !config.is_disabled("XR010") => {
                    if let Some(node) = query
                        .capture_index_for_name("xr_merge_call")
                        .and_then(|i| m.nodes_for_capture_index(i).next())
                    {
                        // `pd.merge(...)` / `df.merge(...)` are pandas, not xarray.
                        if !call_is_from(node, source, &file.imports, "xarray") {
                            continue;
                        }
                        if !is_inside_loop(node) {
                            continue;
                        }
                        let (line, col) = position(&node);
                        diags.push(
                            Diagnostic::new(
                                "XR010",
                                Severity::Warning,
                                path,
                                line,
                                col,
                                "`xr.merge()` inside a for loop — alignment and broadcasting cost is paid on every iteration",
                            )
                            .with_suggestion("Collect datasets in a list, then call `xr.merge(datasets)` once outside the loop")
                            .with_url("https://docs.xarray.dev/en/stable/generated/xarray.merge.html"),
                        );
                    }
                }

                // XR011 — to_netcdf without encoding=
                9 if !config.is_disabled("XR011") => {
                    if let Some(call_node) = query
                        .capture_index_for_name("xr_to_netcdf_call")
                        .and_then(|i| m.nodes_for_capture_index(i).next())
                    {
                        if keyword_arg_present_or_unknown(call_node, source, "encoding") {
                            continue;
                        }
                        let (line, col) = position(&call_node);
                        diags.push(
                            Diagnostic::new(
                                "XR011",
                                Severity::Hint,
                                path,
                                line,
                                col,
                                "`.to_netcdf()` called without `encoding=` — variables are written as float64 with no compression, potentially 5-10× larger than necessary",
                            )
                            .with_suggestion("Add `encoding={var: {\"dtype\": \"float32\", \"zlib\": True, \"complevel\": 4}}` per variable")
                            .with_url("https://docs.xarray.dev/en/stable/user-guide/io.html#writing-encoded-data"),
                        );
                    }
                }

                // XR012 — a pathological literal chunk specification
                10 if !config.is_disabled("XR012") => {
                    if let Some(call_node) = query
                        .capture_index_for_name("xr_chunkspec_call")
                        .and_then(|i| m.nodes_for_capture_index(i).next())
                    {
                        // Alternations in the pattern let tree-sitter surface
                        // structural matches ahead of predicate filtering, so
                        // re-check the callee — same guard NP003 needs.
                        let fn_name = callee_name(call_node, source).unwrap_or("");
                        if !matches!(
                            fn_name,
                            "open_dataset" | "open_mfdataset" | "open_zarr" | "chunk"
                        ) {
                            continue;
                        }
                        // `.chunk()` is xarray's; the `open_*` loaders are only
                        // xarray's when the receiver resolves to it. Without
                        // this, `zarr.open_zarr(...)` and a same-named helper
                        // on an unrelated object both matched.
                        if fn_name != "chunk"
                            && !matches!(
                                call_module(call_node, source, &file.imports),
                                Some("xarray") | None
                            )
                        {
                            continue;
                        }
                        let Some(spec) = chunk_spec_node(call_node, source, fn_name) else {
                            continue;
                        };
                        let verdict = classify_chunk_spec(spec, source);
                        let message = match &verdict {
                            ChunkVerdict::SingletonChunk { dim } => match dim {
                                Some(d) => format!(
                                    "chunk length of 1 along `{d}` — one dask task and one filesystem read per index along that dimension"
                                ),
                                None => "chunk length of 1 — one dask task and one filesystem read per index along that dimension".to_string(),
                            },
                            ChunkVerdict::TriviallySmall { elements } => format!(
                                "chunk of {elements} elements — the scheduler spends longer dispatching each task than the task spends computing"
                            ),
                            ChunkVerdict::Unknown => continue,
                        };
                        let (line, col) = position(&spec);
                        diags.push(
                            Diagnostic::new("XR012", Severity::Warning, path, line, col, message)
                                .with_suggestion(
                                    "Size chunks so each holds at least ~1 M elements (dask's guidance is ≥ 100 MB per chunk); `chunks=\"auto\"` picks a reasonable default",
                                )
                                .with_fix_hint("chunks=\"auto\"")
                                .with_url("https://github.com/greensh16/xray-cs/wiki/xarray-Rules#xr012"),
                        );
                    }
                }

                _ => {}
            }
        }

        diags
    }
}

fn mfdataset_may_pass_parallel_positionally(call: tree_sitter::Node<'_>) -> bool {
    let Some(args) = call.child_by_field_name("arguments") else {
        return false;
    };
    let mut cursor = args.walk();
    let positionals = args.named_children(&mut cursor).filter(|arg| {
        !matches!(
            arg.kind(),
            "keyword_argument" | "dictionary_splat" | "comment"
        )
    });
    // The parallel parameter follows nine positional arguments, from `paths`
    // through `combine`. A splat could supply it even when fewer appear here.
    positionals
        .enumerate()
        .any(|(index, arg)| index == 9 || arg.kind() == "list_splat")
}

/// The name of the function being called: the attribute for `a.b()`, the bare
/// identifier for `b()`.
fn callee_name<'a>(call_node: tree_sitter::Node<'_>, source: &'a [u8]) -> Option<&'a str> {
    let func = call_node.child_by_field_name("function")?;
    let name_node = match func.kind() {
        "attribute" => func.child_by_field_name("attribute")?,
        "identifier" => func,
        _ => return None,
    };
    Some(node_text(&name_node, source))
}

/// The node holding the chunk specification for XR012.
///
/// `open_*` take it as `chunks=`; `.chunk()` accepts either a single
/// positional argument or per-dimension keywords, and the keyword spelling
/// (`ds.chunk(time=1)`) is folded into the same singleton verdict by handing
/// back the offending value node.
fn chunk_spec_node<'t>(
    call_node: tree_sitter::Node<'t>,
    source: &[u8],
    fn_name: &str,
) -> Option<tree_sitter::Node<'t>> {
    if let Some(v) = keyword_arg_value_node(call_node, source, "chunks") {
        return Some(v);
    }
    if fn_name != "chunk" {
        return None;
    }
    let args = call_node.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    // `ds.chunk({"time": 1})` — first positional argument.
    for arg in args.named_children(&mut cursor) {
        if arg.kind() != "keyword_argument" {
            return Some(arg);
        }
    }
    // `ds.chunk(time=1, lat=180)` — report the first keyword whose value is a
    // literal 1, since that is the whole of the finding.
    let mut cursor = args.walk();
    args.named_children(&mut cursor)
        .filter(|a| a.kind() == "keyword_argument")
        .find_map(|a| {
            let value = a.child_by_field_name("value")?;
            matches!(
                classify_chunk_spec(value, source),
                ChunkVerdict::SingletonChunk { .. }
            )
            .then_some(value)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_source;

    /// Rule IDs fired by `src`, in line order.
    ///
    /// Calls `XarrayRules::check` directly rather than `rules::run_all`, so a
    /// failure points at this rule set alone — import gating and the
    /// cross-domain redundancy filter are deliberately not in the way.
    fn ids(src: &str) -> Vec<&'static str> {
        let parsed = parse_source(src.to_string()).unwrap();
        let mut diags = XarrayRules::check(&parsed, "<test>", &Config::default());
        diags.sort_by_key(|d| (d.line, d.rule_id));
        diags.into_iter().map(|d| d.rule_id).collect()
    }

    fn fires(rule: &'static str, src: &str) -> bool {
        ids(src).contains(&rule)
    }

    const IMPORTS: &str = "import xarray as xr\n";

    #[test]
    fn xr001_open_without_chunks() {
        assert!(fires(
            "XR001",
            &format!("{IMPORTS}ds = xr.open_dataset('a.nc')\n")
        ));
        assert!(!fires(
            "XR001",
            &format!("{IMPORTS}ds = xr.open_dataset('a.nc', chunks='auto')\n")
        ));
        assert!(!fires(
            "XR001",
            &format!("{IMPORTS}ds = xr.open_dataset('a.nc', chunks=None)\n")
        ));
        assert!(!fires(
            "XR001",
            &format!("{IMPORTS}ds = xr.open_mfdataset('*.nc')\n")
        ));
        assert!(!fires(
            "XR001",
            &format!("{IMPORTS}ds = custom.open_dataset('a.nc')\n")
        ));
    }

    #[test]
    fn xr002_values_property_but_not_method() {
        assert!(fires(
            "XR002",
            &format!("{IMPORTS}ds = xr.open_dataset('a.nc', chunks='auto')\nv = ds.values\n")
        ));
        assert!(!fires(
            "XR002",
            &format!("{IMPORTS}d = {{}}\nfor k in d.values():\n    pass\n")
        ));
    }

    #[test]
    fn xr003_dimension_names_only() {
        assert!(fires(
            "XR003",
            &format!(
                "{IMPORTS}ds = xr.open_dataset('a.nc', chunks='auto')\nfor t in ds.time:\n    pass\n"
            )
        ));
        // An ordinary attribute is not a dimension.
        assert!(!fires(
            "XR003",
            &format!("{IMPORTS}for f in self.files:\n    pass\n")
        ));
    }

    #[test]
    fn xr004_float_coordinates_including_negative() {
        assert!(fires("XR004", &format!("{IMPORTS}x = ds.sel(lat=33.5)\n")));
        assert!(fires("XR004", &format!("{IMPORTS}x = ds.sel(lat=-33.5)\n")));
        assert!(!fires(
            "XR004",
            &format!("{IMPORTS}x = ds.sel(time='2020')\n")
        ));
    }

    #[test]
    fn xr005_compute_inside_a_loop_only() {
        assert!(fires(
            "XR005",
            &format!("{IMPORTS}for p in parts:\n    ds.sel(t=p).compute()\n")
        ));
        assert!(!fires("XR005", &format!("{IMPORTS}ds.compute()\n")));
    }

    #[test]
    fn xr006_to_array_without_dim() {
        assert!(fires("XR006", &format!("{IMPORTS}a = ds.to_array()\n")));
        assert!(!fires(
            "XR006",
            &format!("{IMPORTS}a = ds.to_array(dim='v')\n")
        ));
    }

    #[test]
    fn xr007_concat_in_loop_is_xarray_only() {
        assert!(fires(
            "XR007",
            &format!("{IMPORTS}for f in files:\n    out = xr.concat([out, f], dim='time')\n")
        ));
        // pandas concat is NP002's business, not XR007's.
        assert!(!fires(
            "XR007",
            &format!(
                "{IMPORTS}import pandas as pd\nfor f in files:\n    out = pd.concat([out, f])\n"
            )
        ));
    }

    #[test]
    fn xr008_open_mfdataset_without_parallel() {
        assert!(fires(
            "XR008",
            &format!("{IMPORTS}ds = xr.open_mfdataset('*.nc', chunks='auto')\n")
        ));
        assert!(!fires(
            "XR008",
            &format!("{IMPORTS}ds = xr.open_mfdataset('*.nc', chunks='auto', parallel=True)\n")
        ));
        assert!(!fires(
            "XR008",
            "import xarray as xr\nfrom dask_setup import setup_dask_client\nsetup_dask_client(workload_type='io')\nds = xr.open_mfdataset('*.nc', chunks='auto')\n"
        ));
    }

    #[test]
    fn xr008_leaves_explicit_or_unknown_parallel_settings_alone() {
        for call in [
            "xr.open_mfdataset(paths, parallel=False)",
            "xr.open_mfdataset(paths, parallel=setting)",
            "xr.open_mfdataset(paths, **opts)",
            "xr.open_mfdataset(paths, *opts)",
            "xr.open_mfdataset(paths, None, None, 'no_conflicts', None, None, 'all', 'different', 'by_coords', False)",
            "custom.open_mfdataset(paths)",
        ] {
            assert!(!fires("XR008", &format!("{IMPORTS}{call}\n")), "{call}");
        }
        assert!(fires(
            "XR008",
            "from xarray import open_mfdataset\nopen_mfdataset(paths)\n"
        ));
    }

    #[test]
    fn xr001_and_xr008_are_advisory() {
        let parsed = parse_source(format!(
            "{IMPORTS}xr.open_dataset('a.nc')\nxr.open_mfdataset('*.nc')\n"
        ))
        .unwrap();
        let diags = XarrayRules::check(&parsed, "analysis.py", &Config::default());
        for rule in ["XR001", "XR008"] {
            let diag = diags.iter().find(|d| d.rule_id == rule).unwrap();
            assert!(diag.fix.is_none(), "{diag:?}");
            assert!(diag.suggestion.is_some(), "{diag:?}");
        }
    }

    #[test]
    fn xr010_merge_in_loop_is_xarray_only() {
        assert!(fires(
            "XR010",
            &format!("{IMPORTS}for f in files:\n    out = xr.merge([out, f])\n")
        ));
        assert!(!fires(
            "XR010",
            &format!("{IMPORTS}out = xr.merge(items)\n")
        ));
    }

    #[test]
    fn xr011_to_netcdf_without_encoding() {
        assert!(fires("XR011", &format!("{IMPORTS}ds.to_netcdf('o.nc')\n")));
        assert!(!fires(
            "XR011",
            &format!("{IMPORTS}ds.to_netcdf('o.nc', encoding=enc)\n")
        ));
    }

    #[test]
    fn kwargs_splat_silences_missing_keyword_rules() {
        // The keyword may well be in **opts, so a "missing keyword" rule
        // cannot claim it is absent.
        assert!(!fires(
            "XR001",
            &format!("{IMPORTS}ds = xr.open_dataset('a.nc', **opts)\n")
        ));
        assert!(!fires(
            "XR011",
            &format!("{IMPORTS}ds.to_netcdf('o.nc', **opts)\n")
        ));
    }

    #[test]
    fn disabled_rules_do_not_fire() {
        let src = format!("{IMPORTS}ds = xr.open_dataset('a.nc')\n");
        let parsed = parse_source(src).unwrap();
        let mut config = Config::default();
        config.disable.insert("XR001".to_string());
        let diags = XarrayRules::check(&parsed, "<test>", &config);
        assert!(diags.iter().all(|d| d.rule_id != "XR001"));
    }
}
