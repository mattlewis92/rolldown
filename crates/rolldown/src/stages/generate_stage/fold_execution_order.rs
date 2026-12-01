use oxc_index::IndexVec;
use rolldown_common::{
  ImportKind, ModuleIdx, ModuleTable, NormalModule, StmtInfo, StmtInfoMeta, SymbolRef, SymbolRefDb,
  WrapKind, side_effects::DeterminedSideEffects,
};
use rolldown_utils::BitSet;
use rustc_hash::{FxHashMap, FxHashSet};

use super::GenerateStage;

/// The order in which each entry runs the modules it loads statically. `exec_order` comes from one
/// walk over all entries, so it gives a module the position that the first entry to reach it
/// gives it; another entry can run two modules the other way round. This walk is the one of
/// `sort_modules`, started from one entry. Entries are walked when a check first needs them.
///
/// A dynamic entry runs after the modules that every importer has loaded already
/// (`already_loaded_atoms_by_entry`), so its walk gives them no position: they ran before any
/// module of the entry, and the entries that load them check their order.
pub(super) struct EntryOrders<'a> {
  module_table: &'a ModuleTable,
  entry_module_by_bit: &'a [ModuleIdx],
  order_sensitive: &'a IndexVec<ModuleIdx, bool>,
  module_to_atom_idx: &'a IndexVec<ModuleIdx, Option<usize>>,
  atom_modules: &'a [Vec<ModuleIdx>],
  already_loaded_atoms_by_entry: &'a [BitSet],
  by_entry_bit: FxHashMap<usize, EntryOrder>,
  /// Computed when a walk first needs it.
  common_ran_before: Option<CommonRanBefore>,
  /// The modules that walks have entered, kept between walks to save the allocation.
  entered: ModuleMarks,
  /// See `EntryOrder::class`. Keyed by the modules that the walk runs before the entry module.
  class_by_walk: FxHashMap<Vec<ModuleIdx>, usize>,
  class_count: usize,
  /// Whether a module imports the module statically. Computed when a walk first needs it.
  statically_imported: Option<IndexVec<ModuleIdx, bool>>,
}

/// The atoms loaded already for every dynamic entry that has modules that ran before it, such as
/// the atoms of the only static entry, with what their modules import outside them (see
/// `reached_outside_atoms`). The walk of each such entry then searches only from its other atoms.
struct CommonRanBefore {
  atoms: BitSet,
  reached: FxHashSet<ModuleIdx>,
}

pub(super) struct EntryOrder {
  positions: Positions,
  /// The modules whose position matters (see `GenerateStage::order_sensitive_modules`), with
  /// their positions, sorted by position.
  pub(super) order_sensitive: Vec<(u32, ModuleIdx)>,
  /// Whether the entry runs two modules of one atom that matter against their `exec_order`. An
  /// atom stays in one chunk, which runs them in `exec_order`, so no move can keep the order of
  /// such an entry.
  pub(super) runs_an_atom_out_of_order: bool,
  /// Entries of one class decide every check alike, so a check needs only one of them. They run
  /// the same modules at the same positions, except their own entry modules, which no module
  /// imports and whose position does not matter. A check reads the position of a module that does
  /// not matter only through `Span::first` of the receiving node, and only when that node has more
  /// than one bit. No module imports such an entry module, so it stays in an atom that only its own
  /// entry loads, and no check reads its position.
  pub(super) class: usize,
}

/// The position of each module that an entry loads statically. An entry that loads a large part of
/// the modules keeps the positions in a vector indexed by module, which reads faster than a map.
enum Positions {
  Dense(IndexVec<ModuleIdx, u32>),
  Sparse(FxHashMap<ModuleIdx, u32>),
}

/// Marks a module without a position in `Positions::Dense`.
const NO_POSITION: u32 = u32::MAX;

impl EntryOrder {
  /// The position of the module if the entry loads it statically.
  pub(super) fn position(&self, module_idx: ModuleIdx) -> Option<u32> {
    match &self.positions {
      Positions::Dense(positions) => {
        Some(positions[module_idx]).filter(|&position| position != NO_POSITION)
      }
      Positions::Sparse(positions) => positions.get(&module_idx).copied(),
    }
  }

  /// The positions of those of `modules` that the entry loads statically.
  pub(super) fn positions<'m>(
    &'m self,
    modules: &'m [ModuleIdx],
  ) -> impl Iterator<Item = u32> + 'm {
    modules.iter().filter_map(|&module_idx| self.position(module_idx))
  }
}

impl<'a> EntryOrders<'a> {
  pub(super) fn new(
    module_table: &'a ModuleTable,
    entry_module_by_bit: &'a [ModuleIdx],
    order_sensitive: &'a IndexVec<ModuleIdx, bool>,
    module_to_atom_idx: &'a IndexVec<ModuleIdx, Option<usize>>,
    atom_modules: &'a [Vec<ModuleIdx>],
    already_loaded_atoms_by_entry: &'a [BitSet],
  ) -> Self {
    Self {
      module_table,
      entry_module_by_bit,
      order_sensitive,
      module_to_atom_idx,
      atom_modules,
      already_loaded_atoms_by_entry,
      by_entry_bit: FxHashMap::default(),
      common_ran_before: None,
      entered: ModuleMarks::default(),
      class_by_walk: FxHashMap::default(),
      class_count: 0,
      statically_imported: None,
    }
  }

  /// See `EntryOrder::class`. `exited` holds the modules of the walk in the order they run, so the
  /// entry module comes last.
  fn class_of(&mut self, entry_module: ModuleIdx, exited: &[ModuleIdx]) -> usize {
    let module_table = self.module_table;
    let statically_imported = self.statically_imported.get_or_insert_with(|| {
      let mut imported = IndexVec::from_vec(vec![false; module_table.modules.len()]);
      for module in &module_table.modules {
        for record in module.import_records().iter().filter(|record| record.kind.is_static()) {
          if let Some(module_idx) = record.resolved_module {
            imported[module_idx] = true;
          }
        }
      }
      imported
    });
    let shares_class = !self.order_sensitive[entry_module] && !statically_imported[entry_module];
    let before_entry = shares_class.then(|| &exited[..exited.len() - 1]);
    if let Some(&class) = before_entry.and_then(|before_entry| self.class_by_walk.get(before_entry))
    {
      return class;
    }
    let class = self.class_count;
    self.class_count += 1;
    if let Some(before_entry) = before_entry {
      self.class_by_walk.insert(before_entry.to_vec(), class);
    }
    class
  }

  /// See `CommonRanBefore`. The entries whose atom is loaded already have nothing that ran before
  /// them, so they do not count.
  fn common_ran_before(&self) -> CommonRanBefore {
    let mut atoms: Option<BitSet> = None;
    for (loaded_atoms, &entry_module) in
      self.already_loaded_atoms_by_entry.iter().zip(self.entry_module_by_bit)
    {
      if loaded_atoms.is_empty() || is_in_atoms(self.module_to_atom_idx, loaded_atoms, entry_module)
      {
        continue;
      }
      match &mut atoms {
        Some(atoms) => atoms.intersect(loaded_atoms),
        None => atoms = Some(loaded_atoms.clone()),
      }
    }
    let atoms = atoms.unwrap_or_else(|| BitSet::new(0));
    let reached = reached_outside_atoms(
      self.module_table,
      self.module_to_atom_idx,
      self.atom_modules,
      &atoms,
      &atoms,
      None,
    );
    CommonRanBefore { atoms, reached }
  }

  /// The orders of the entries of `entry_bits`, in that order.
  pub(super) fn walk(&mut self, entry_bits: &[usize]) -> Vec<&EntryOrder> {
    for &entry_bit in entry_bits {
      if self.by_entry_bit.contains_key(&entry_bit) {
        continue;
      }
      let entry_module = self.entry_module_by_bit[entry_bit];
      let loaded_atoms = &self.already_loaded_atoms_by_entry[entry_bit];
      let module_table = self.module_table;
      let module_to_atom_idx = self.module_to_atom_idx;
      let order_sensitive = self.order_sensitive;
      // A dynamic entry without importers counts every atom as loaded already, its own one too, so
      // nothing ran before it and its walk keeps them all.
      let has_ran_before =
        !loaded_atoms.is_empty() && !is_in_atoms(module_to_atom_idx, loaded_atoms, entry_module);
      if has_ran_before && self.common_ran_before.is_none() {
        self.common_ran_before = Some(self.common_ran_before());
      }
      let ran_before = self.common_ran_before.as_ref().filter(|_| has_ran_before).map(|common| {
        let mut own_atoms = loaded_atoms.clone();
        own_atoms.subtract(&common.atoms);
        let reached = reached_outside_atoms(
          module_table,
          module_to_atom_idx,
          self.atom_modules,
          &own_atoms,
          loaded_atoms,
          Some(&common.reached),
        );
        RanBefore { atoms: loaded_atoms, common_reached: &common.reached, reached }
      });
      self.entered.clear(module_table.modules.len());
      let exited = walk_entry(
        module_table,
        entry_module,
        module_to_atom_idx,
        ran_before.as_ref(),
        &mut self.entered,
      );
      drop(ran_before);
      let class = self.class_of(entry_module, &exited);
      let order = entry_order(module_table, order_sensitive, module_to_atom_idx, &exited, class);
      self.by_entry_bit.insert(entry_bit, order);
    }
    entry_bits.iter().map(|entry_bit| &self.by_entry_bit[entry_bit]).collect()
  }
}

/// The modules that the entry loads statically, in the order that it runs them.
fn walk_entry(
  module_table: &ModuleTable,
  entry_module: ModuleIdx,
  module_to_atom_idx: &IndexVec<ModuleIdx, Option<usize>>,
  ran_before: Option<&RanBefore<'_>>,
  entered: &mut ModuleMarks,
) -> Vec<ModuleIdx> {
  enum Step {
    Enter(ModuleIdx),
    Exit(ModuleIdx),
  }
  let ran_before = |module_idx: ModuleIdx| {
    ran_before.is_some_and(|ran_before| ran_before.contains(module_to_atom_idx, module_idx))
  };
  let mut exited = vec![];
  let mut stack = vec![Step::Enter(entry_module)];
  while let Some(step) = stack.pop() {
    match step {
      Step::Enter(module_idx) => {
        if !ran_before(module_idx) && entered.insert(module_idx) {
          stack.push(Step::Exit(module_idx));
          stack.extend(
            module_table[module_idx]
              .import_records()
              .iter()
              .filter(|record| record.kind.is_static())
              .filter_map(|record| record.resolved_module)
              .rev()
              .map(Step::Enter),
          );
        }
      }
      Step::Exit(module_idx) => exited.push(module_idx),
    }
  }
  exited
}

fn entry_order(
  module_table: &ModuleTable,
  order_sensitive: &IndexVec<ModuleIdx, bool>,
  module_to_atom_idx: &IndexVec<ModuleIdx, Option<usize>>,
  exited: &[ModuleIdx],
  class: usize,
) -> EntryOrder {
  let positioned = || {
    exited.iter().enumerate().map(|(position, &module_idx)| {
      (u32::try_from(position).expect("Too many modules, u32 overflowed."), module_idx)
    })
  };
  let module_count = module_table.modules.len();
  let positions = if exited.len() * DENSE_SHARE >= module_count {
    let mut positions = IndexVec::from_vec(vec![NO_POSITION; module_count]);
    for (position, module_idx) in positioned() {
      positions[module_idx] = position;
    }
    Positions::Dense(positions)
  } else {
    Positions::Sparse(positioned().map(|(position, module_idx)| (module_idx, position)).collect())
  };
  let order_sensitive: Vec<(u32, ModuleIdx)> =
    positioned().filter(|&(_, module_idx)| order_sensitive[module_idx]).collect();
  let mut last_exec_order_by_atom = FxHashMap::default();
  let runs_an_atom_out_of_order = order_sensitive.iter().any(|&(_, module_idx)| {
    let Some(atom_idx) = module_to_atom_idx[module_idx] else {
      return false;
    };
    let exec_order = module_table[module_idx].exec_order();
    last_exec_order_by_atom.insert(atom_idx, exec_order).is_some_and(|last| last > exec_order)
  });
  EntryOrder { positions, order_sensitive, runs_an_atom_out_of_order, class }
}

/// A set of modules that `clear` empties without touching each module: a module is in the set when
/// its mark is the current one.
#[derive(Default)]
struct ModuleMarks {
  marks: IndexVec<ModuleIdx, u32>,
  mark: u32,
}

impl ModuleMarks {
  fn clear(&mut self, module_count: usize) {
    if self.marks.len() < module_count {
      self.marks = IndexVec::from_vec(vec![0; module_count]);
      self.mark = 0;
    }
    if self.mark == u32::MAX {
      self.marks.iter_mut().for_each(|mark| *mark = 0);
      self.mark = 0;
    }
    self.mark += 1;
  }

  fn insert(&mut self, module_idx: ModuleIdx) -> bool {
    let inserted = self.marks[module_idx] != self.mark;
    self.marks[module_idx] = self.mark;
    inserted
  }
}

/// An entry that loads at least one module in `DENSE_SHARE` keeps its positions in a vector.
const DENSE_SHARE: usize = 8;

/// The modules that ran before a dynamic entry: those of the atoms that every importer has loaded
/// already, and the modules and externals that they import statically, directly or not.
struct RanBefore<'r> {
  atoms: &'r BitSet,
  /// What the modules of `atoms` import outside them (see `reached_outside_atoms`), in two parts:
  /// what the atoms of `CommonRanBefore` import, and the rest.
  common_reached: &'r FxHashSet<ModuleIdx>,
  reached: FxHashSet<ModuleIdx>,
}

impl RanBefore<'_> {
  fn contains(
    &self,
    module_to_atom_idx: &IndexVec<ModuleIdx, Option<usize>>,
    module_idx: ModuleIdx,
  ) -> bool {
    is_in_atoms(module_to_atom_idx, self.atoms, module_idx)
      || self.common_reached.contains(&module_idx)
      || self.reached.contains(&module_idx)
  }
}

fn is_in_atoms(
  module_to_atom_idx: &IndexVec<ModuleIdx, Option<usize>>,
  atoms: &BitSet,
  module_idx: ModuleIdx,
) -> bool {
  module_to_atom_idx[module_idx].is_some_and(|atom_idx| {
    atoms.has_bit(atom_idx.try_into().expect("Too many atoms, u32 overflowed."))
  })
}

/// The modules outside `atoms` that the modules of `atoms` import statically, directly or not, such
/// as externals, except those in `known`. The search starts from the atoms of `from_atoms`. What the
/// other atoms of `atoms` import outside them is in `known`, so the search stops at the modules of
/// `atoms` and of `known`.
fn reached_outside_atoms(
  module_table: &ModuleTable,
  module_to_atom_idx: &IndexVec<ModuleIdx, Option<usize>>,
  atom_modules: &[Vec<ModuleIdx>],
  from_atoms: &BitSet,
  atoms: &BitSet,
  known: Option<&FxHashSet<ModuleIdx>>,
) -> FxHashSet<ModuleIdx> {
  let mut reached = FxHashSet::default();
  let mut stack: Vec<ModuleIdx> = from_atoms
    .index_of_one()
    .flat_map(|atom_idx| {
      let atom_idx = atom_idx as usize;
      atom_modules[atom_idx]
        .iter()
        .copied()
        .filter(move |&module_idx| module_to_atom_idx[module_idx] == Some(atom_idx))
    })
    .collect();
  while let Some(module_idx) = stack.pop() {
    for dependency in module_table[module_idx]
      .import_records()
      .iter()
      .filter(|record| record.kind.is_static())
      .filter_map(|record| record.resolved_module)
    {
      if !is_in_atoms(module_to_atom_idx, atoms, dependency)
        && known.is_none_or(|known| !known.contains(&dependency))
        && reached.insert(dependency)
      {
        stack.push(dependency);
      }
    }
  }
  reached
}

/// The externals whose position matters that `modules` import statically. An external import is
/// written at the top of the importing chunk, so it runs before the chunk's body.
pub(super) fn imported_order_sensitive_externals(
  modules: &[ModuleIdx],
  module_table: &ModuleTable,
  order_sensitive: &IndexVec<ModuleIdx, bool>,
) -> Vec<ModuleIdx> {
  let mut externals: Vec<ModuleIdx> = modules
    .iter()
    .filter_map(|&module_idx| module_table[module_idx].as_normal())
    .flat_map(|module| module.import_records.iter())
    .filter(|record| record.kind == ImportKind::Import)
    .filter_map(|record| record.resolved_module)
    .filter(|&dep_idx| module_table[dep_idx].is_external() && order_sensitive[dep_idx])
    .collect();
  externals.sort_unstable();
  externals.dedup();
  externals
}

impl GenerateStage<'_> {
  /// Whether the position of each module matters. A module matters when it has a side effect of
  /// its own, or when it reads, as its module evaluates, a binding of another module that can
  /// change: another module's side effect can change it, so the read must stay on its side of that
  /// side effect. An external matters when it has side effects. A wrapped module runs when an
  /// importer calls its wrapper, not when its chunk loads, and the runtime module only sets up
  /// rolldown's helpers, so neither matters.
  pub(super) fn order_sensitive_modules(&self) -> IndexVec<ModuleIdx, bool> {
    self
      .link_output
      .module_table
      .modules
      .iter()
      .map(|module| {
        let module_idx = module.idx();
        if let Some(normal_module) = module.as_normal() {
          module_idx != self.link_output.runtime.id()
            && self.link_output.metas[module_idx].wrap_kind() == WrapKind::None
            && (self.module_has_own_side_effects(normal_module)
              || self.module_reads_changing_binding(normal_module))
        } else {
          module.side_effects().has_side_effects()
        }
      })
      .collect()
  }

  fn module_has_own_side_effects(&self, module: &NormalModule) -> bool {
    match module.side_effects {
      DeterminedSideEffects::UserDefined(user_defined) => user_defined,
      DeterminedSideEffects::NoTreeshake => true,
      DeterminedSideEffects::Analyzed(false) => false,
      // The analyzed verdict is propagated from dependencies, so read the module's own statements.
      DeterminedSideEffects::Analyzed(true) => {
        let meta = &self.link_output.metas[module.idx];
        self.link_output.stmt_infos[module.idx].iter_enumerated().any(|(stmt_idx, stmt_info)| {
          meta.stmt_info_included.has_bit(stmt_idx)
            && stmt_info.eval_flags.has_side_effect_for_tree_shaking()
            && !is_plain_esm_import(stmt_info, module)
        })
      }
    }
  }

  /// Whether an included statement other than a function declaration reads a binding of another
  /// module that is not a constant: a `let` or `var` that its module can reassign later, for
  /// example from a function another module calls.
  fn module_reads_changing_binding(&self, module: &NormalModule) -> bool {
    let meta = &self.link_output.metas[module.idx];
    let symbol_db = &self.link_output.symbol_db;
    self.link_output.stmt_infos[module.idx].iter_enumerated().any(|(stmt_idx, stmt_info)| {
      meta.stmt_info_included.has_bit(stmt_idx)
        && !declares_only_functions(stmt_info, symbol_db)
        && stmt_info.referenced_symbols.iter().any(|reference| {
          let canonical = symbol_db.canonical_ref_for(*reference.symbol_ref());
          canonical.owner != module.idx
            && self.link_output.module_table[canonical.owner].is_normal()
            && !canonical.is_declared_by_const(symbol_db)
            && !canonical.is_declared_by_function(symbol_db)
            && !canonical.is_not_reassigned(symbol_db)
            && !self.is_generated_stable_binding(canonical)
        })
    })
  }

  /// Whether the binding is one that rolldown generates and whose value a read cannot see change:
  /// a module's namespace object, which its module builds once, or the wrapper of a wrapped module,
  /// which only reassigns itself to remember its first call. The symbols of both carry no
  /// `IsNotReassigned` flag, so without this every importer of a wrapped CommonJS module or of a
  /// namespace object would count as order-sensitive. The call of a wrapper runs the wrapped
  /// module, which `order_sensitive_modules` already leaves out for that reason.
  fn is_generated_stable_binding(&self, symbol: SymbolRef) -> bool {
    self.link_output.module_table[symbol.owner]
      .as_normal()
      .is_some_and(|owner| owner.namespace_object_ref == symbol)
      || self.link_output.metas[symbol.owner].wrapper_ref == Some(symbol)
  }
}

/// A function declaration reads its references when it is called, not when its module runs.
fn declares_only_functions(stmt_info: &StmtInfo, symbol_db: &SymbolRefDb) -> bool {
  !stmt_info.declared_symbols.is_empty()
    && stmt_info
      .declared_symbols
      .iter()
      .all(|declared| declared.inner().is_declared_by_function(symbol_db))
}

/// An `import` or `export … from` runs its target at the target's own position. A re-export that
/// merges dynamic exports keeps a `__reExport` call of its own, and a `require` runs in place.
fn is_plain_esm_import(stmt_info: &StmtInfo, module: &NormalModule) -> bool {
  !stmt_info.import_records.is_empty()
    && !stmt_info.meta.contains(StmtInfoMeta::ReExportDynamicExports)
    && stmt_info
      .import_records
      .iter()
      .all(|&record_idx| module.import_records[record_idx].kind == ImportKind::Import)
}
