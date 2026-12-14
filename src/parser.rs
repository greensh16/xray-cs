use crate::bindings::Bindings;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use tree_sitter::{Node, Parser, Tree};

/// A parsed Python source file ready for rule inspection.
pub struct ParsedFile {
    pub source: String,
    pub tree: Tree,
    pub imports: ImportContext,
    pub suppressions: Suppressions,
    /// What each name in each scope was assigned from — lets rules check a
    /// receiver's library instead of guessing from its method name.
    pub bindings: Bindings,
}

/// Which scientific libraries are imported in this file — used to
/// gate rules so we only flag e.g. xarray patterns if xarray is present.
#[derive(Debug, Default, Clone)]
pub struct ImportContext {
    pub xarray: bool,
    pub dask: bool,
    /// The project imports `dask_setup`, whose client and topology helpers
    /// imply a Dask workload even when `dask` itself is never imported.
    pub dask_setup: bool,
    pub numpy: bool,
    pub pandas: bool,
    pub netcdf4: bool,
    pub zarr: bool,
    pub h5py: bool,
    pub scipy: bool,
    /// Any library or statically resolved helper configuration that only makes
    /// sense on a GPU is present.
    ///
    /// Not a rule domain of its own — JOB004 uses it to answer "was the GPU
    /// this job asked for ever going to be touched?". Deliberately generous:
    /// torch and tensorflow have CPU-only builds, but a script that imports
    /// one and requests a GPU is not the mistake JOB004 exists to catch.
    /// `setup_dask_client(..., workload_type="gpu")` also counts because
    /// dask_setup owns GPU worker construction even without a direct CuPy import.
    pub gpu: bool,
    /// Binding name → canonical top-level module.
    /// `import xarray as xr` → `"xr" → "xarray"`;
    /// `import dask.array as dsa` → `"dsa" → "dask"`;
    /// `import numpy` → `"numpy" → "numpy"`.
    ///
    /// Rules used to hard-code the conventional aliases (`xr`, `np`, `da`,
    /// `pd`), which both missed unconventional aliases and mis-attributed
    /// calls on unrelated objects.
    pub aliases: HashMap<String, String>,
    /// Name bound by `from <module> import <name>` → that module.
    /// `from xarray import concat` → `"concat" → "xarray"`.
    pub from_imports: HashMap<String, String>,
    /// Local binding → original symbol for renamed `from` imports.
    from_import_aliases: HashMap<String, String>,
    dask_setup_workload: DaskSetupWorkload,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum DaskSetupWorkload {
    #[default]
    Unset,
    Cpu,
    Io,
    Mixed,
    Gpu,
    Unknown,
}

impl DaskSetupWorkload {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unset, value) | (value, Self::Unset) => value,
            (left, right) if left == right => left,
            _ => Self::Unknown,
        }
    }
}

impl ImportContext {
    /// Whether a statically resolvable `dask_setup` client uses its threaded
    /// I/O topology. This matters for NetCDF/HDF5, whose process-wide lock
    /// makes that topology serialize reads.
    pub fn dask_setup_uses_io(&self) -> bool {
        self.dask_setup_workload == DaskSetupWorkload::Io
    }

    /// The module a receiver identifier refers to, if it is an imported alias.
    pub fn module_of_binding(&self, binding: &str) -> Option<&str> {
        self.aliases.get(binding).map(String::as_str)
    }

    /// The module a bare name was imported from, if any.
    pub fn module_of_name(&self, name: &str) -> Option<&str> {
        self.from_imports.get(name).map(String::as_str)
    }

    /// The name this file binds `module` to — `"numpy"` → `"np"`.
    ///
    /// Returns `None` when the file has no direct import of the module.
    ///
    /// Deterministic: a module bound more than once (`import numpy` plus
    /// `import numpy as np`) yields the lexicographically smallest binding
    /// rather than whichever the hash map happened to yield first.
    pub fn binding_for_module(&self, module: &str) -> Option<&str> {
        self.aliases
            .iter()
            .filter(|(_, m)| m.as_str() == module)
            .map(|(b, _)| b.as_str())
            .min()
    }

    /// Fold another context's imports into this one.
    ///
    /// Used by the notebook reader, where each cell is parsed separately but
    /// the *notebook* is one namespace: `import xarray as xr` in cell 1 has to
    /// gate — and resolve aliases for — cell 5.
    ///
    /// `other` is destructured exhaustively on purpose. Adding a field to
    /// `ImportContext` must fail to compile here rather than silently not be
    /// merged: that is exactly how `scipy`, `gpu`, `aliases` and
    /// `from_imports` came to be missing, which left every alias-resolving
    /// rule dead in notebooks while the same code in a `.py` file reported
    /// normally.
    ///
    /// Bindings are first-wins, and cells are merged in order, so the result
    /// does not depend on the order cells happened to finish parsing.
    pub fn merge_from(&mut self, other: &Self) {
        let Self {
            xarray,
            dask,
            dask_setup,
            numpy,
            pandas,
            netcdf4,
            zarr,
            h5py,
            scipy,
            gpu,
            aliases,
            from_imports,
            from_import_aliases,
            dask_setup_workload,
        } = other;

        self.xarray |= xarray;
        self.dask |= dask;
        self.dask_setup |= dask_setup;
        self.numpy |= numpy;
        self.pandas |= pandas;
        self.netcdf4 |= netcdf4;
        self.zarr |= zarr;
        self.h5py |= h5py;
        self.scipy |= scipy;
        self.gpu |= gpu;
        self.dask_setup_workload = self.dask_setup_workload.merge(*dask_setup_workload);

        for (binding, module) in aliases {
            self.aliases
                .entry(binding.clone())
                .or_insert_with(|| module.clone());
        }
        for (name, module) in from_imports {
            if let std::collections::hash_map::Entry::Vacant(entry) =
                self.from_imports.entry(name.clone())
            {
                entry.insert(module.clone());
                if let Some(symbol) = from_import_aliases.get(name) {
                    self.from_import_aliases
                        .insert(name.clone(), symbol.clone());
                }
            }
        }
    }

    /// Scan the top-level import statements using AST node traversal to build
    /// the context. This avoids false positives from string literals or
    /// comments that happen to contain library names.
    fn from_tree(root: Node<'_>, source: &[u8]) -> Self {
        let mut ctx = ImportContext::default();

        let mut cursor = root.walk();
        for child in root.children(&mut cursor) {
            match child.kind() {
                // `import xarray` or `import xarray as xr` or `import dask.array as da`
                "import_statement" => {
                    let mut c = child.walk();
                    for name_node in child.children(&mut c) {
                        // The binding introduced into the local namespace:
                        // the alias if there is one, otherwise the first
                        // component of the dotted path (`import dask.array`
                        // binds `dask`).
                        let (module_root, binding) = match name_node.kind() {
                            "dotted_name" => (name_node, None),
                            "aliased_import" => {
                                let Some(n) = name_node.child_by_field_name("name") else {
                                    continue;
                                };
                                let alias = name_node
                                    .child_by_field_name("alias")
                                    .map(|a| node_text(&a, source));
                                (n, alias)
                            }
                            _ => continue,
                        };
                        // Only look at the leading identifier of the dotted path
                        if let Some(first) = module_root.child(0)
                            && first.kind() == "identifier"
                        {
                            let name = node_text(&first, source);
                            Self::mark_by_name(&mut ctx, name);
                            let binding = binding.unwrap_or(name);
                            ctx.aliases.insert(binding.to_string(), name.to_string());
                        }
                    }
                }
                // `from xarray import DataArray` or `from dask.array import from_delayed`
                "import_from_statement" => {
                    if let Some(module_node) = child.child_by_field_name("module_name") {
                        // First identifier in the dotted module path
                        let Some(first) = module_node.child(0) else {
                            continue;
                        };
                        if first.kind() != "identifier" {
                            continue;
                        }
                        let module = node_text(&first, source);
                        Self::mark_by_name(&mut ctx, module);

                        // Record every name this statement binds, so a bare
                        // `concat(...)` can be traced back to xarray.
                        let mut nc = child.walk();
                        for imported in child.children(&mut nc) {
                            if imported.id() == module_node.id() {
                                continue;
                            }
                            match imported.kind() {
                                "dotted_name" => {
                                    if let Some(n) = imported.child(0) {
                                        let name = node_text(&n, source);
                                        ctx.from_imports
                                            .insert(name.to_string(), module.to_string());
                                        ctx.from_import_aliases.remove(name);
                                    }
                                }
                                "aliased_import" => {
                                    if let (Some(alias), Some(symbol)) = (
                                        imported.child_by_field_name("alias"),
                                        imported.child_by_field_name("name"),
                                    ) {
                                        let name = node_text(&alias, source).to_string();
                                        ctx.from_imports.insert(name.clone(), module.to_string());
                                        ctx.from_import_aliases
                                            .insert(name, node_text(&symbol, source).to_string());
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        ctx.detect_dask_setup_usage(root, source);
        ctx
    }

    /// Enrich an already-merged import context with calls in this syntax tree.
    /// Notebook cells need this second pass because the import may live in an
    /// earlier cell while `setup_dask_client(...)` lives in a later one.
    pub(crate) fn detect_dask_setup_usage(&mut self, root: Node<'_>, source: &[u8]) {
        if !self.dask_setup {
            return;
        }

        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            let mut cursor = node.walk();
            stack.extend(node.children(&mut cursor));
            if node.kind() != "call" || call_module(node, source, self) != Some("dask_setup") {
                continue;
            }
            let Some(function) = node.child_by_field_name("function") else {
                continue;
            };
            let name = match function.kind() {
                "identifier" => {
                    let binding = node_text(&function, source);
                    self.from_import_aliases
                        .get(binding)
                        .map_or(binding, String::as_str)
                }
                "attribute" => {
                    let Some(attr) = function.child_by_field_name("attribute") else {
                        continue;
                    };
                    node_text(&attr, source)
                }
                _ => continue,
            };

            let workload_node =
                keyword_arg_value_node(node, source, "workload_type").or_else(|| {
                    if name == "setup_dask_client" {
                        first_positional_arg(node)
                    } else {
                        None
                    }
                });
            let explicit_workload = workload_node.map(|n| dask_setup_workload(n, source));

            // A GPU topology is itself evidence that the requested device will
            // be used. Users should not need a redundant direct CuPy import to
            // silence JOB004 when dask_setup owns GPU worker construction.
            if explicit_workload == Some(DaskSetupWorkload::Gpu) {
                self.gpu = true;
            }

            let observed = match name {
                "setup_dask_client" | "DaskClientContext" => {
                    explicit_workload.unwrap_or_else(|| {
                        if has_keyword_arg(node, source, "profile")
                            || has_keyword_arg(node, source, "config")
                            || has_keyword_arg(node, source, "multi_node_config")
                            || has_dictionary_splat(node)
                        {
                            DaskSetupWorkload::Unknown
                        } else {
                            // dask_setup 2.x resolves an otherwise unspecified
                            // workload to its library default, `"io"`.
                            DaskSetupWorkload::Io
                        }
                    })
                }
                "setup_pbs_cluster" | "setup_slurm_cluster" | "setup_interactive_cluster" => {
                    explicit_workload.unwrap_or_else(|| {
                        if has_keyword_arg(node, source, "config")
                            || first_positional_arg(node).is_some()
                            || has_dictionary_splat(node)
                        {
                            DaskSetupWorkload::Unknown
                        } else {
                            // The direct multi-node helpers default to their
                            // MultiNodeConfig CPU topology.
                            DaskSetupWorkload::Cpu
                        }
                    })
                }
                // Constructing a config is enough to establish GPU intent for
                // JOB004, but not enough to prove which client consumes it.
                "DaskSetupConfig" | "MultiNodeConfig" => DaskSetupWorkload::Unset,
                _ => DaskSetupWorkload::Unset,
            };
            self.dask_setup_workload = self.dask_setup_workload.merge(observed);
        }
    }

    fn mark_by_name(ctx: &mut Self, module: &str) {
        // (see GPU_MODULES below for the `gpu` flag)
        match module {
            "xarray" => ctx.xarray = true,
            "dask" => ctx.dask = true,
            "dask_setup" => ctx.dask_setup = true,
            "numpy" => ctx.numpy = true,
            "pandas" => ctx.pandas = true,
            "netCDF4" | "netcdf4" => ctx.netcdf4 = true,
            "zarr" => ctx.zarr = true,
            "h5py" => ctx.h5py = true,
            "scipy" => ctx.scipy = true,
            _ => {}
        }
        if GPU_MODULES.contains(&module) {
            ctx.gpu = true;
        }
    }
}

fn first_positional_arg(call: Node<'_>) -> Option<Node<'_>> {
    let arguments = call.child_by_field_name("arguments")?;
    let mut cursor = arguments.walk();
    arguments.named_children(&mut cursor).find(|arg| {
        !matches!(
            arg.kind(),
            "keyword_argument" | "list_splat" | "dictionary_splat"
        )
    })
}

fn dask_setup_workload(node: Node<'_>, source: &[u8]) -> DaskSetupWorkload {
    let value = node_text(&node, source).trim();
    let value = value
        .strip_prefix(['r', 'R', 'u', 'U'])
        .unwrap_or(value)
        .trim_matches(['\'', '"'])
        .to_ascii_lowercase();
    match value.as_str() {
        "cpu" => DaskSetupWorkload::Cpu,
        "io" => DaskSetupWorkload::Io,
        "mixed" => DaskSetupWorkload::Mixed,
        "gpu" => DaskSetupWorkload::Gpu,
        // `auto`, variables and expressions cannot establish a static
        // topology. Keep xray quiet rather than guessing.
        _ => DaskSetupWorkload::Unknown,
    }
}

/// Top-level modules whose presence means the script intends to use a GPU.
///
/// Only the leading component of the dotted path is matched, so `import
/// torch.nn`, `from cupy import asarray` and `import jax.numpy as jnp` all
/// count. `numba` is deliberately absent: the overwhelming majority of numba
/// use is `@njit` on the CPU, so treating it as GPU intent would silence
/// JOB004 on exactly the jobs it exists to catch.
const GPU_MODULES: &[&str] = &[
    "cupy",
    "cupyx",
    "torch",
    "tensorflow",
    "jax",
    "cudf",
    "cuml",
    "cugraph",
    "cusignal",
    "cuspatial",
    "pycuda",
    "cuda",
    "pyopencl",
    "dask_cuda",
    "rmm",
];

/// Per-file and per-line inline suppression state, built from
/// `# xray: disable=RULE_ID` and `# xray: disable-file=RULE_ID` comments.
#[derive(Debug, Default)]
pub struct Suppressions {
    /// Rules suppressed for the entire file
    pub file_level: HashSet<String>,
    /// Rules suppressed on a specific 1-based line number
    pub line_level: HashMap<usize, HashSet<String>>,
}

impl Suppressions {
    /// Returns true if `rule_id` is suppressed, either file-wide or on `line`.
    pub fn is_suppressed(&self, rule_id: &str, line: usize) -> bool {
        self.file_level.contains(rule_id)
            || self
                .line_level
                .get(&line)
                .is_some_and(|s| s.contains(rule_id))
    }

    /// Collect suppressions from the file's **comment nodes**.
    ///
    /// Scanning raw lines for `# xray:` also matched the text inside string
    /// literals and docstrings, so a documentation example showing how to
    /// suppress a rule silenced that rule for real code — a
    /// `disable-file=` inside a docstring took out the whole file.
    fn from_tree(root: Node<'_>, source: &[u8]) -> Self {
        let mut s = Suppressions::default();
        let mut stack = vec![root];

        while let Some(node) = stack.pop() {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                stack.push(child);
            }
            if node.kind() != "comment" {
                continue;
            }
            let text = node_text(&node, source);
            let Some(pos) = text.find("# xray:") else {
                continue;
            };
            let line_num = node.start_position().row + 1;
            let after = text[pos + 7..].trim_start();

            if let Some(rules_str) = after.strip_prefix("disable-file=") {
                // File-wide: # xray: disable-file=XR001,XR002
                for rule in split_rule_ids(rules_str) {
                    s.file_level.insert(rule);
                }
            } else if let Some(rules_str) = after.strip_prefix("disable=") {
                // Line-level: # xray: disable=XR001
                for rule in split_rule_ids(rules_str) {
                    s.line_level.entry(line_num).or_default().insert(rule);
                }
            }
        }
        s
    }
}

/// Split a comma-separated rule list, upper-casing each ID.
///
/// Rule IDs are case-insensitive in `--disable` and in `xray.toml`; inline
/// suppressions follow the same rule so `# xray: disable=xr001` works.
fn split_rule_ids(list: &str) -> impl Iterator<Item = String> + '_ {
    list.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_uppercase())
}

pub fn parse_file(path: &str) -> Result<ParsedFile> {
    // Read raw bytes so we handle non-ASCII path characters on all platforms
    // and gracefully recover from non-UTF-8 bytes (e.g. latin-1 comments)
    // by replacing them with the UTF-8 replacement character rather than
    // returning a hard error.
    let bytes = std::fs::read(path).map_err(|e| anyhow::anyhow!("cannot read {path}: {e}"))?;
    let source = String::from_utf8_lossy(&bytes).into_owned();
    parse_source(source)
}

pub fn parse_source(source: String) -> Result<ParsedFile> {
    // Normalise Windows CRLF line endings to LF so that:
    //  1. tree-sitter row numbers match our 1-based line numbers.
    //  2. Suppression comment scanning via `str::lines()` behaves correctly.
    // This is a no-op on files that already use LF.
    let source = source.replace("\r\n", "\n");
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_python::LANGUAGE.into())?;

    let tree = parser
        .parse(&source, None)
        .ok_or_else(|| anyhow::anyhow!("tree-sitter failed to produce a parse tree"))?;

    let imports = ImportContext::from_tree(tree.root_node(), source.as_bytes());
    let suppressions = Suppressions::from_tree(tree.root_node(), source.as_bytes());
    let bindings = Bindings::build(tree.root_node(), source.as_bytes(), &imports);

    Ok(ParsedFile {
        source,
        tree,
        imports,
        suppressions,
        bindings,
    })
}

/// Convenience: get 1-based (line, col) from a tree-sitter node
pub fn position(node: &Node<'_>) -> (usize, usize) {
    let p = node.start_position();
    (p.row + 1, p.column + 1)
}

/// Extract the UTF-8 text of a node
pub fn node_text<'a>(node: &Node<'_>, source: &'a [u8]) -> &'a str {
    node.utf8_text(source).unwrap_or("<invalid utf8>")
}

/// Returns true if `call_node` has a keyword_argument whose name exactly matches `kw`.
/// Uses AST traversal rather than substring matching to avoid false positives.
pub fn has_keyword_arg(call_node: Node<'_>, source: &[u8], kw: &str) -> bool {
    let mut cursor = call_node.walk();
    for child in call_node.children(&mut cursor) {
        if child.kind() == "argument_list" {
            let mut arg_cursor = child.walk();
            for arg in child.children(&mut arg_cursor) {
                if arg.kind() == "keyword_argument"
                    && let Some(name_node) = arg.child_by_field_name("name")
                    && node_text(&name_node, source) == kw
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Is `node` evaluated repeatedly — i.e. inside the body of a `for` or `while`
/// loop, or inside a comprehension?
///
/// Three cases the previous `for_statement`-only ancestor walk got wrong:
///   * `while` loops were invisible, so `.compute()` in a `while` was missed.
///   * Comprehensions were invisible, so `[x.compute() for x in items]` — the
///     exact anti-pattern these rules exist to catch — was missed.
///   * The loop *header* counted as the loop: `for row in ds.compute():`
///     evaluates the call once, but was reported as a per-iteration compute.
pub fn is_inside_loop(node: Node<'_>) -> bool {
    let mut current = node;
    // Set when we pass through a comprehension's iterable, which is evaluated
    // once rather than per element.
    let mut skip_next_comprehension = false;

    while let Some(parent) = current.parent() {
        match parent.kind() {
            "for_statement" | "while_statement" => {
                // Only the body repeats; `left`/`right`/`alternative` do not.
                if parent
                    .child_by_field_name("body")
                    .is_some_and(|body| body.id() == current.id())
                {
                    return true;
                }
            }
            "for_in_clause" => {
                if parent
                    .child_by_field_name("right")
                    .is_some_and(|right| right.id() == current.id())
                {
                    skip_next_comprehension = true;
                }
            }
            "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression" => {
                if skip_next_comprehension {
                    skip_next_comprehension = false;
                } else {
                    return true;
                }
            }
            _ => {}
        }
        current = parent;
    }
    false
}

/// Left-most identifier of an attribute chain: `dask.array.concatenate` → `dask`.
/// Returns `None` when the chain is rooted in something other than a plain
/// name (`ds.mean().compute()`), which is precisely when a rule cannot tell
/// which library the receiver belongs to.
pub fn attribute_root<'a>(node: Node<'_>, source: &'a [u8]) -> Option<&'a str> {
    let mut current = node;
    loop {
        match current.kind() {
            "identifier" => return Some(node_text(&current, source)),
            "attribute" => current = current.child_by_field_name("object")?,
            _ => return None,
        }
    }
}

/// Which library does this call belong to?
///
/// Resolves through the file's import aliases, so `xr.concat(...)`,
/// `xarray.concat(...)` and `from xarray import concat; concat(...)` all
/// answer `"xarray"`, while `pd.concat(...)` answers `"pandas"` and
/// `out.merge(...)` — an unknown receiver — answers `None`.
pub fn call_module<'a>(
    call_node: Node<'_>,
    source: &[u8],
    imports: &'a ImportContext,
) -> Option<&'a str> {
    let func = call_node.child_by_field_name("function")?;
    match func.kind() {
        "identifier" => imports.module_of_name(node_text(&func, source)),
        "attribute" => {
            let root = attribute_root(func.child_by_field_name("object")?, source)?;
            // `import scipy.integrate as integrate` binds an alias; `from
            // scipy import integrate` binds a *name*. Both spell the same
            // call `integrate.quad(...)`, so the second form has to resolve
            // too — without the fallback every `from <pkg> import <submodule>`
            // style receiver answered `None`.
            imports
                .module_of_binding(root)
                .or_else(|| imports.module_of_name(root))
        }
        _ => None,
    }
}

/// Does `call_node` belong to `module` (e.g. `"xarray"`)?
pub fn call_is_from(
    call_node: Node<'_>,
    source: &[u8],
    imports: &ImportContext,
    module: &str,
) -> bool {
    call_module(call_node, source, imports) == Some(module)
}

/// Where a new keyword argument can be inserted into `call_node`.
///
/// Returns an insertion offset and the separator to prefix in all three shapes:
/// `f()` → none, `f(a)` → `", "`, `f(a,)` → `" "`.
/// For multiline calls, keep a trailing comment and closing delimiter in place.
pub fn kwarg_insertion_point(call_node: Node<'_>, _source: &[u8]) -> Option<(usize, &'static str)> {
    let args = call_node.child_by_field_name("arguments")?;
    if args.kind() != "argument_list" || args.has_error() {
        return None;
    }
    let close = args.child(args.child_count().checked_sub(1)? as u32)?;
    if close.kind() != ")" {
        return None;
    }
    let mut cursor = args.walk();
    let last = args
        .children(&mut cursor)
        .filter(|node| !matches!(node.kind(), "(" | ")" | "comment"))
        .last();
    match last {
        Some(last) => {
            let at = if last.end_position().row == close.start_position().row {
                close.start_byte()
            } else {
                last.end_byte()
            };
            let sep = if last.kind() == "," { " " } else { ", " };
            Some((at, sep))
        }
        None => Some((close.start_byte(), "")),
    }
}

/// Does the call forward `**kwargs`?
///
/// When it does, a "missing keyword argument" rule cannot know whether the
/// keyword is present — `xr.open_dataset(path, **opts)` may well set `chunks`
/// — so those rules stay quiet rather than reporting a definite miss.
pub fn has_dictionary_splat(call_node: Node<'_>) -> bool {
    let mut cursor = call_node.walk();
    for child in call_node.children(&mut cursor) {
        if child.kind() == "argument_list" {
            let mut arg_cursor = child.walk();
            for arg in child.children(&mut arg_cursor) {
                if arg.kind() == "dictionary_splat" {
                    return true;
                }
            }
        }
    }
    false
}

/// True when the keyword is present, or when the call forwards `**kwargs` and
/// therefore *might* set it.  Used by every "missing keyword" rule.
pub fn keyword_arg_present_or_unknown(call_node: Node<'_>, source: &[u8], kw: &str) -> bool {
    has_keyword_arg(call_node, source, kw) || has_dictionary_splat(call_node)
}
/// The value **node** of keyword argument `kw`, for fixes that rewrite it in
/// place rather than re-emitting the whole call.
pub fn keyword_arg_value_node<'t>(
    call_node: Node<'t>,
    source: &[u8],
    kw: &str,
) -> Option<Node<'t>> {
    let mut cursor = call_node.walk();
    for child in call_node.children(&mut cursor) {
        if child.kind() == "argument_list" {
            let mut arg_cursor = child.walk();
            for arg in child.children(&mut arg_cursor) {
                if arg.kind() == "keyword_argument"
                    && let Some(name_node) = arg.child_by_field_name("name")
                    && node_text(&name_node, source) == kw
                {
                    return arg.child_by_field_name("value");
                }
            }
        }
    }
    None
}

/// Returns the raw source text of the value of the keyword argument named `kw`
/// in `call_node`, or `None` if no such keyword argument exists.
/// The returned text includes quotes for string literals (e.g. `"scipy"`).
pub fn keyword_arg_value<'a>(call_node: Node<'_>, source: &'a [u8], kw: &str) -> Option<&'a str> {
    let mut cursor = call_node.walk();
    for child in call_node.children(&mut cursor) {
        if child.kind() == "argument_list" {
            let mut arg_cursor = child.walk();
            for arg in child.children(&mut arg_cursor) {
                if arg.kind() == "keyword_argument"
                    && let Some(name_node) = arg.child_by_field_name("name")
                    && node_text(&name_node, source) == kw
                    && let Some(val_node) = arg.child_by_field_name("value")
                {
                    return Some(node_text(&val_node, source));
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn suppressions(src: &str) -> Suppressions {
        parse_source(src.to_string()).unwrap().suppressions
    }

    #[test]
    fn line_suppression_applies_to_its_own_line() {
        let s = suppressions(
            "import xarray as xr\nds = xr.open_dataset('a.nc')  # xray: disable=XR001\n",
        );
        assert!(s.is_suppressed("XR001", 2));
        assert!(!s.is_suppressed("XR001", 1));
        assert!(!s.is_suppressed("XR002", 2));
    }

    #[test]
    fn keyword_insertion_points_preserve_trailing_comments() {
        for (source, expected) in [
            ("f()", "f(flag=True)"),
            ("f(a)", "f(a, flag=True)"),
            ("f(a,)", "f(a, flag=True)"),
            ("f(\n    a,  # path\n)", "f(\n    a, flag=True  # path\n)"),
            ("f(\n    a  # path\n)", "f(\n    a, flag=True  # path\n)"),
        ] {
            let parsed = parse_source(source.to_owned()).unwrap();
            let statement = parsed.tree.root_node().named_child(0).unwrap();
            let call = statement.named_child(0).unwrap();
            let (offset, separator) = kwarg_insertion_point(call, source.as_bytes()).unwrap();
            let mut fixed = source.to_owned();
            fixed.insert_str(offset, &format!("{separator}flag=True"));
            assert_eq!(fixed, expected);
            assert!(!parse_source(fixed).unwrap().tree.root_node().has_error());
        }
    }

    #[test]
    fn file_suppression_applies_everywhere() {
        let s = suppressions("# xray: disable-file=XR001\nimport xarray as xr\n");
        assert!(s.is_suppressed("XR001", 1));
        assert!(s.is_suppressed("XR001", 99));
    }

    #[test]
    fn rule_ids_are_case_insensitive() {
        // `--disable xr001` and `disable = ["xr001"]` both work; inline
        // suppressions must not be the one place that is case-sensitive.
        let s = suppressions(
            "import xarray as xr\nds = xr.open_dataset('a.nc')  # xray: disable=xr001\n",
        );
        assert!(s.is_suppressed("XR001", 2));
    }

    #[test]
    fn comma_separated_ids_all_register() {
        let s = suppressions("x = 1  # xray: disable=XR001,XR002 , np004\n");
        assert!(s.is_suppressed("XR001", 1));
        assert!(s.is_suppressed("XR002", 1));
        assert!(s.is_suppressed("NP004", 1));
    }

    #[test]
    fn suppressions_inside_a_docstring_are_ignored() {
        // A docstring showing users how to suppress a rule must not actually
        // suppress it — `disable-file=` in a docstring silenced whole files.
        let s = suppressions(
            "import xarray as xr\n\
             def helper():\n\
             \x20   \"\"\"\n\
             \x20   Example:\n\
             \x20       ds = xr.open_dataset('a.nc')  # xray: disable-file=XR001\n\
             \x20   \"\"\"\n\
             \x20   return None\n",
        );
        assert!(
            !s.is_suppressed("XR001", 5),
            "text inside a docstring must not suppress anything"
        );
        assert!(s.file_level.is_empty());
    }

    #[test]
    fn suppressions_inside_a_string_literal_are_ignored() {
        let s = suppressions("msg = \"# xray: disable-file=XR001\"\n");
        assert!(s.file_level.is_empty());
    }

    #[test]
    fn trailing_comment_after_code_still_counts() {
        // The comment is a real comment node, just not at the start of a line.
        let s = suppressions("x = compute()  # xray: disable=DK001\n");
        assert!(s.is_suppressed("DK001", 1));
    }

    #[test]
    fn merge_from_carries_flags_and_alias_maps() {
        // Notebook cell 1: the imports.
        let a = parse_source(
            "import xarray as xr\nimport scipy.integrate as integrate\nfrom dask import array\n"
                .to_string(),
        )
        .unwrap()
        .imports;
        // Notebook cell 5: no imports of its own.
        let mut b = parse_source("out = xr.concat(parts, dim='time')\n".to_string())
            .unwrap()
            .imports;
        assert!(!b.xarray, "precondition: cell 5 imports nothing itself");

        b.merge_from(&a);

        // Domain gates, including the ones added after this merge was first
        // written — the bug that made SP rules unreachable in notebooks.
        assert!(b.xarray);
        assert!(b.scipy);
        assert!(b.dask);
        // Alias maps, without which `call_module` answers None and every
        // library-gated rule goes quiet.
        assert_eq!(b.module_of_binding("xr"), Some("xarray"));
        assert_eq!(b.module_of_binding("integrate"), Some("scipy"));
        assert_eq!(b.module_of_name("array"), Some("dask"));
    }

    #[test]
    fn merge_from_is_first_binding_wins() {
        let mut first = parse_source("import numpy as np\n".to_string())
            .unwrap()
            .imports;
        let second = parse_source("import nonsense as np\n".to_string())
            .unwrap()
            .imports;
        first.merge_from(&second);
        assert_eq!(
            first.module_of_binding("np"),
            Some("numpy"),
            "an earlier cell's binding must win, so the merge is order-stable"
        );
    }

    #[test]
    fn dask_setup_imports_and_workloads_are_recognised() {
        let io = parse_source(
            "from dask_setup import setup_dask_client\nclient, cluster, tmp = setup_dask_client()\n"
                .to_string(),
        )
        .unwrap();
        assert!(io.imports.dask_setup);
        assert!(!io.imports.dask, "dask itself was not imported");
        assert!(io.imports.dask_setup_uses_io());

        let cpu = parse_source(
            "import dask_setup as helpers\nhelpers.setup_dask_client('cpu')\n".to_string(),
        )
        .unwrap();
        assert!(cpu.imports.dask_setup);
        assert!(!cpu.imports.dask_setup_uses_io());

        let configured = parse_source(
            "from dask_setup import setup_dask_client\nsetup_dask_client(profile='climate_analysis')\n"
                .to_string(),
        )
        .unwrap();
        assert!(!configured.imports.dask_setup_uses_io());
    }

    #[test]
    fn dask_setup_gpu_workload_counts_as_gpu_intent() {
        for source in [
            "from dask_setup import setup_dask_client\nsetup_dask_client(workload_type='gpu')\n",
            "from dask_setup import setup_dask_client as setup\nsetup('gpu')\n",
            "import dask_setup as ds\nds.DaskSetupConfig(workload_type=\"gpu\")\n",
        ] {
            let parsed = parse_source(source.to_string()).unwrap();
            assert!(parsed.imports.gpu, "GPU intent missed in {source}");
        }
    }

    #[test]
    fn crlf_sources_keep_their_line_numbers() {
        let s = suppressions("import xarray as xr\r\nx = 1  # xray: disable=XR001\r\n");
        assert!(s.is_suppressed("XR001", 2));
    }
}
