use std::collections::{BTreeMap, BTreeSet, VecDeque};

use rustc_hash::{FxHashMap, FxHashSet};
#[cfg(feature = "load")]
use serde::ser::{SerializeMap, SerializeSeq, SerializeStruct};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::{
    grammars::{LexicalGrammar, SyntaxGrammar, VariableType},
    rules::{Alias, AliasMap, Symbol, SymbolView},
    strpool::StrId,
};
use crate::{grammars::InlinedProductionMap, strpool::StrPool};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ChildType {
    Normal(Symbol),
    Aliased(Alias),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FieldInfo {
    pub quantity: ChildQuantity,
    pub types: Vec<ChildType>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VariableInfo {
    pub fields: FxHashMap<StrId, FieldInfo>,
    pub children: FieldInfo,
    pub children_without_fields: FieldInfo,
    pub has_multi_step_production: bool,
}

#[derive(Debug, PartialEq, Eq, Default)]
#[cfg(feature = "load")]
struct NodeInfoJSON {
    kind: StrId,
    named: bool,
    root: bool,
    extra: bool,
    fields: Option<NodeFields>,
    children: Option<FieldInfoJSON>,
    subtypes: Option<Vec<NodeTypeRef>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg(feature = "load")]
struct NodeTypeRef {
    kind: StrId,
    named: bool,
}

#[derive(Debug, PartialEq, Eq)]
#[cfg(feature = "load")]
struct FieldInfoJSON {
    multiple: bool,
    required: bool,
    types: Vec<NodeTypeRef>,
}

#[cfg(feature = "load")]
impl Default for FieldInfoJSON {
    fn default() -> Self {
        Self {
            multiple: false,
            required: true,
            types: Vec::new(),
        }
    }
}

#[cfg(feature = "load")]
type NodeFields = BTreeMap<StrId, FieldInfoJSON>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildQuantity {
    exists: bool,
    required: bool,
    multiple: bool,
}

impl Default for ChildQuantity {
    fn default() -> Self {
        Self::one()
    }
}

impl ChildQuantity {
    #[must_use]
    const fn zero() -> Self {
        Self {
            exists: false,
            required: false,
            multiple: false,
        }
    }

    #[must_use]
    const fn one() -> Self {
        Self {
            exists: true,
            required: true,
            multiple: false,
        }
    }

    const fn append(&mut self, other: Self) {
        if other.exists {
            if self.exists || other.multiple {
                self.multiple = true;
            }
            if other.required {
                self.required = true;
            }
            self.exists = true;
        }
    }

    const fn union(&mut self, other: Self) -> bool {
        let mut result = false;
        if !self.exists && other.exists {
            result = true;
            self.exists = true;
        }
        if self.required && !other.required {
            result = true;
            self.required = false;
        }
        if !self.multiple && other.multiple {
            result = true;
            self.multiple = true;
        }
        result
    }
}

pub type VariableInfoResult<T> = Result<T, VariableInfoError>;

#[derive(Debug, Error, PartialEq, Eq, Serialize, Deserialize)]
pub enum VariableInfoError {
    #[error(transparent)]
    InvalidSupertype(InvalidSupertypeError),
    #[error("Named alias `{0}` conflicts with a supertype of the same name.")]
    SupertypeAliasCollision(Box<str>),
}

#[derive(Debug, Error, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvalidSupertypeError {
    pub supertype: Box<str>,
    pub child: Option<Box<str>>,
}

impl std::fmt::Display for InvalidSupertypeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let supertype = &self.supertype;
        write!(
            f,
            "Supertypes must have a single visible child, but `{supertype}` can have multiple."
        )?;

        if let Some(child) = &self.child {
            write!(
                f,
                " The hidden child `{child}` can expand into multiple nodes. Consider making `{child}` visible."
            )?;
        }

        Ok(())
    }
}

/// Compute a summary of the public-facing structure of each variable in the
/// grammar. Each variable in the grammar corresponds to a distinct public-facing
/// node type.
///
/// The information collected about each node type `N` is:
/// 1. `child_types` - The types of visible children that can appear within `N`.
/// 2. `fields` - The fields that `N` can have. Data regarding each field:
///    * `types` - The types of visible children the field can contain.
///    * `optional` - Do `N` nodes always have this field?
///    * `multiple` - Can `N` nodes have multiple children for this field?
/// 3. `children_without_fields` - The *other* named children of `N` that are not associated with
///    fields. Data regarding these children:
///    * `types` - The types of named children with no field.
///    * `optional` - Do `N` nodes always have at least one named child with no field?
///    * `multiple` - Can `N` nodes have multiple named children with no field?
///
/// Each summary must account for some indirect factors:
/// 1. hidden nodes. When a parent node `N` has a hidden child `C`, the visible children of `C`
///    *appear* to be direct children of `N`.
/// 2. aliases. If a parent node type `M` is aliased as some other type `N`, then nodes which
///    *appear* to have type `N` may have internal structure based on `M`.
pub fn get_variable_info(
    syntax_grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
    default_aliases: &AliasMap,
    inlines: &InlinedProductionMap,
    str_pool: &StrPool,
) -> VariableInfoResult<Vec<VariableInfo>> {
    validate_supertype_aliases(syntax_grammar, default_aliases, inlines, str_pool)?;
    let mut result = compute_variable_info_fixed_point(
        syntax_grammar,
        lexical_grammar,
        default_aliases,
        inlines,
    );
    validate_supertype_structure(
        &result,
        syntax_grammar,
        lexical_grammar,
        default_aliases,
        inlines,
        str_pool,
    )?;
    strip_hidden_child_types(&mut result, syntax_grammar, lexical_grammar);
    Ok(result)
}

/// Reject aliases that have the same public identity as a canonical supertype.
/// The node-types schema cannot represent one identity as both an abstract supertype
/// and a concrete aliased node.
fn validate_supertype_aliases(
    syntax_grammar: &SyntaxGrammar,
    default_aliases: &AliasMap,
    inlines: &InlinedProductionMap,
    str_pool: &StrPool,
) -> VariableInfoResult<()> {
    if syntax_grammar.supertype_symbols.is_empty() {
        return Ok(());
    }

    let supertype_names: FxHashSet<StrId> = syntax_grammar
        .supertype_symbols
        .iter()
        .map(|symbol| {
            let SymbolView::NonTerminal(index) = symbol.view() else {
                unreachable!();
            };
            syntax_grammar.variables[usize::from(index)].name
        })
        .collect();

    let mut is_inlined = vec![false; syntax_grammar.variables.len()];
    for symbol in &syntax_grammar.variables_to_inline {
        if let SymbolView::NonTerminal(index) = symbol.view() {
            is_inlined[usize::from(index)] = true;
        }
    }
    let mut colliding_names = FxHashSet::default();
    for alias in default_aliases.values() {
        if alias.is_named && supertype_names.contains(&alias.value) {
            colliding_names.insert(alias.value);
        }
    }
    for (i, &inlined) in is_inlined.iter().enumerate() {
        if inlined {
            continue;
        }
        for original_prod_id in syntax_grammar.variable_prod_ids(i) {
            #[expect(clippy::or_fun_call, reason = "`from_ref` is just a cast")]
            let production_ids = inlines
                .fully_inlined_prod_ids(original_prod_id)
                .unwrap_or(std::slice::from_ref(&original_prod_id));
            for &prod_id in production_ids {
                for step in syntax_grammar.production(prod_id).steps {
                    if let Some(alias) = step.alias()
                        && alias.is_named
                        && supertype_names.contains(&alias.value)
                    {
                        colliding_names.insert(alias.value);
                    }
                }
            }
        }
    }

    if !colliding_names.is_empty() {
        for supertype_symbol in &syntax_grammar.supertype_symbols {
            let SymbolView::NonTerminal(index) = supertype_symbol.view() else {
                unreachable!();
            };
            let supertype = &syntax_grammar.variables[usize::from(index)];
            if colliding_names.contains(&supertype.name) {
                return Err(VariableInfoError::SupertypeAliasCollision(
                    str_pool.resolve(supertype.name).to_string().into(),
                ));
            }
        }
    }

    Ok(())
}

/// Iteratively compute variable info for every syntax variable until a fixed
/// point is reached. Each variable's summary can depend on the summaries of
/// other hidden variables, and variables can have mutually recursive structure,
/// so we loop until no more changes occur.
fn compute_variable_info_fixed_point(
    syntax_grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
    default_aliases: &AliasMap,
    inlines: &InlinedProductionMap,
) -> Vec<VariableInfo> {
    VariableInfoBuilder::new(syntax_grammar, lexical_grammar, default_aliases, inlines).build()
}

struct VariableInfoBuilder<'a> {
    syntax_grammar: &'a SyntaxGrammar,
    lexical_grammar: &'a LexicalGrammar,
    default_aliases: &'a AliasMap,
    inlines: &'a InlinedProductionMap,
    is_inlined: Vec<bool>,
    is_supertype: Vec<bool>,
    result: Vec<VariableInfo>,
    dependents: Vec<Vec<usize>>,
    self_dependent: Vec<bool>,
    production_field_quantities: FxHashMap<StrId, ChildQuantity>,
    merge_scratch: Vec<ChildType>,
}

impl<'a> VariableInfoBuilder<'a> {
    fn new(
        syntax_grammar: &'a SyntaxGrammar,
        lexical_grammar: &'a LexicalGrammar,
        default_aliases: &'a AliasMap,
        inlines: &'a InlinedProductionMap,
    ) -> Self {
        let var_count = syntax_grammar.variables.len();
        let mut is_inlined = vec![false; var_count];
        for symbol in &syntax_grammar.variables_to_inline {
            if let SymbolView::NonTerminal(index) = symbol.view() {
                is_inlined[usize::from(index)] = true;
            }
        }
        let mut is_supertype = vec![false; var_count];
        for symbol in &syntax_grammar.supertype_symbols {
            if let SymbolView::NonTerminal(index) = symbol.view() {
                is_supertype[usize::from(index)] = true;
            }
        }
        Self {
            syntax_grammar,
            lexical_grammar,
            default_aliases,
            inlines,
            is_inlined,
            is_supertype,
            result: vec![VariableInfo::default(); var_count],
            dependents: vec![Vec::new(); var_count],
            self_dependent: vec![false; var_count],
            production_field_quantities: FxHashMap::default(),
            merge_scratch: Vec::new(),
        }
    }

    fn build(mut self) -> Vec<VariableInfo> {
        let var_count = self.result.len();
        let mut changed_pass1 = vec![false; var_count];
        let mut needs_pass2 = vec![false; var_count];

        // Pass 1: initialize every non-inlined variable and record reverse dependencies
        // on hidden/supertype children.
        for i in 0..var_count {
            if self.is_inlined[i] {
                continue;
            }
            let mut variable_info = VariableInfo::default();
            let (var_changed, needs_revisit) = self.update_variable(i, &mut variable_info, false);
            changed_pass1[i] = var_changed;
            needs_pass2[i] = needs_revisit;
            self.result[i] = variable_info;
        }

        // Pass 2+: dirty-driven worklist over variables that deferred quantity updates,
        // discovered fields after their first production, or depend on a changed child.
        let mut worklist = VecDeque::new();
        let mut in_worklist = vec![false; var_count];
        for (i, &needs) in needs_pass2.iter().enumerate() {
            if needs {
                in_worklist[i] = true;
                worklist.push_back(i);
            }
        }
        for (child, &changed) in changed_pass1.iter().enumerate() {
            if changed {
                for &parent in &self.dependents[child] {
                    if !in_worklist[parent] {
                        in_worklist[parent] = true;
                        worklist.push_back(parent);
                    }
                }
            }
        }

        while let Some(i) = worklist.pop_front() {
            in_worklist[i] = false;
            let mut variable_info = if self.self_dependent[i] {
                self.result[i].clone()
            } else {
                std::mem::take(&mut self.result[i])
            };
            let (var_changed, needs_revisit) = self.update_variable(i, &mut variable_info, true);
            self.result[i] = variable_info;

            if needs_revisit && !in_worklist[i] {
                in_worklist[i] = true;
                worklist.push_back(i);
            }
            if var_changed {
                for &parent in &self.dependents[i] {
                    if !in_worklist[parent] {
                        in_worklist[parent] = true;
                        worklist.push_back(parent);
                    }
                }
            }
        }

        self.result
    }

    /// Re-evaluate variable `i`'s summary across its inlined productions.
    /// Returns `(var_changed, needs_revisit)`.
    fn update_variable(
        &mut self,
        i: usize,
        variable_info: &mut VariableInfo,
        initialized: bool,
    ) -> (bool, bool) {
        let mut var_changed = false;
        let mut needs_revisit = false;
        let mut prod_count = 0usize;

        for original_prod_id in self.syntax_grammar.variable_prod_ids(i) {
            #[expect(clippy::or_fun_call, reason = "`from_ref` is just a cast")]
            let production_ids = self
                .inlines
                .fully_inlined_prod_ids(original_prod_id)
                .unwrap_or(std::slice::from_ref(&original_prod_id));
            for &prod_id in production_ids {
                let prev_fields_len = variable_info.fields.len();
                self.production_field_quantities.clear();
                let production = self.syntax_grammar.production(prod_id);
                let mut production_children_quantity = ChildQuantity::zero();
                let mut production_children_without_fields_quantity = ChildQuantity::zero();
                let mut production_has_uninitialized_invisible_children = false;

                if production.steps.len() > 1 && !variable_info.has_multi_step_production {
                    variable_info.has_multi_step_production = true;
                    var_changed = true;
                }

                for step in production.steps {
                    let child_symbol = step.symbol();
                    let child_type = step.child_type(self.default_aliases);
                    let child_var_type = variable_type_for_child_type(
                        &child_type,
                        self.syntax_grammar,
                        self.lexical_grammar,
                    );
                    let child_nt = child_symbol.non_terminal_index().map(usize::from);
                    let child_is_supertype = child_nt.is_some_and(|idx| self.is_supertype[idx]);
                    let child_is_hidden =
                        child_var_type < VariableType::Anonymous && !child_is_supertype;

                    var_changed |= insert_sorted(&mut variable_info.children.types, &child_type);
                    if !child_is_hidden {
                        production_children_quantity.append(ChildQuantity::one());
                    }

                    if let Some(field_name) = step.field() {
                        let field_info = variable_info.fields.entry(field_name).or_default();
                        var_changed |= insert_sorted(&mut field_info.types, &child_type);

                        let production_field_quantity = self
                            .production_field_quantities
                            .entry(field_name)
                            .or_insert_with(ChildQuantity::zero);

                        if child_is_hidden && let Some(index) = child_nt {
                            let child_variable_info = &self.result[index];
                            var_changed |= merge_sorted(
                                &mut field_info.types,
                                &child_variable_info.children.types,
                                &mut self.merge_scratch,
                            );
                            production_field_quantity.append(child_variable_info.children.quantity);
                        } else {
                            production_field_quantity.append(ChildQuantity::one());
                        }
                    } else if child_var_type == VariableType::Named {
                        production_children_without_fields_quantity.append(ChildQuantity::one());
                        var_changed |= insert_sorted(
                            &mut variable_info.children_without_fields.types,
                            &child_type,
                        );
                    }

                    if child_is_hidden && let Some(index) = child_nt {
                        if !initialized {
                            if index == i {
                                self.self_dependent[i] = true;
                            }
                            if self.dependents[index].last() != Some(&i) {
                                self.dependents[index].push(i);
                            }
                        }
                        var_changed |= Self::inherit_hidden_child_info(
                            &self.result[index],
                            step.field().is_none(),
                            variable_info,
                            &mut self.production_field_quantities,
                            &mut production_children_quantity,
                            &mut production_children_without_fields_quantity,
                            &mut self.merge_scratch,
                        );
                    } else if matches!(child_type, ChildType::Normal(_))
                        && child_is_supertype
                        && let Some(index) = child_nt
                    {
                        if !initialized {
                            if index == i {
                                self.self_dependent[i] = true;
                            }
                            if self.dependents[index].last() != Some(&i) {
                                self.dependents[index].push(i);
                            }
                        }
                        var_changed |= Self::inherit_hidden_child_fields(
                            &self.result[index],
                            step.field(),
                            variable_info,
                            &mut self.production_field_quantities,
                            &mut self.merge_scratch,
                        );
                    }

                    if !initialized {
                        let child_index = match child_symbol.view() {
                            SymbolView::External(index) => u32::from(index),
                            SymbolView::Terminal(index) => u32::from(index),
                            SymbolView::NonTerminal(index) => u32::from(index),
                            SymbolView::End | SymbolView::EndOfNonTerminalExtra => unreachable!(),
                        };
                        if child_index as usize >= i {
                            production_has_uninitialized_invisible_children = true;
                        }
                    }
                }

                if production_has_uninitialized_invisible_children {
                    needs_revisit = true;
                } else {
                    var_changed |= variable_info
                        .children
                        .quantity
                        .union(production_children_quantity);
                    var_changed |= variable_info
                        .children_without_fields
                        .quantity
                        .union(production_children_without_fields_quantity);

                    for (field_name, info) in &mut variable_info.fields {
                        var_changed |= info.quantity.union(
                            self.production_field_quantities
                                .get(field_name)
                                .copied()
                                .unwrap_or_else(ChildQuantity::zero),
                        );
                    }
                }

                // If a later production discovered a new field, earlier productions didn't
                // union `ChildQuantity::zero()` into it yet, so revisit `i` once more.
                if prod_count > 0 && variable_info.fields.len() > prev_fields_len {
                    needs_revisit = true;
                }
                prod_count += 1;
            }
        }

        (var_changed, needs_revisit)
    }

    /// Propagate fields, children, and children-without-fields from a hidden
    /// child variable into the parent variable info. Returns whether anything changed.
    fn inherit_hidden_child_info(
        child_variable_info: &VariableInfo,
        step_has_no_field: bool,
        variable_info: &mut VariableInfo,
        production_field_quantities: &mut FxHashMap<StrId, ChildQuantity>,
        production_children_quantity: &mut ChildQuantity,
        production_children_without_fields_quantity: &mut ChildQuantity,
        merge_scratch: &mut Vec<ChildType>,
    ) -> bool {
        let mut did_change = child_variable_info.has_multi_step_production
            && !variable_info.has_multi_step_production;
        if did_change {
            variable_info.has_multi_step_production = true;
        }

        did_change |= Self::inherit_hidden_child_fields(
            child_variable_info,
            None,
            variable_info,
            production_field_quantities,
            merge_scratch,
        );

        production_children_quantity.append(child_variable_info.children.quantity);
        did_change |= merge_sorted(
            &mut variable_info.children.types,
            &child_variable_info.children.types,
            merge_scratch,
        );

        if step_has_no_field {
            let grandchildren_info = &child_variable_info.children_without_fields;
            if !grandchildren_info.types.is_empty() {
                production_children_without_fields_quantity
                    .append(child_variable_info.children_without_fields.quantity);
                did_change |= merge_sorted(
                    &mut variable_info.children_without_fields.types,
                    &child_variable_info.children_without_fields.types,
                    merge_scratch,
                );
            }
        }

        did_change
    }

    fn inherit_hidden_child_fields(
        child_variable_info: &VariableInfo,
        skipped_field: Option<StrId>,
        variable_info: &mut VariableInfo,
        production_field_quantities: &mut FxHashMap<StrId, ChildQuantity>,
        merge_scratch: &mut Vec<ChildType>,
    ) -> bool {
        let mut did_change = false;

        for (&field_name, child_field_info) in &child_variable_info.fields {
            if Some(field_name) == skipped_field {
                continue;
            }
            production_field_quantities
                .entry(field_name)
                .or_insert_with(ChildQuantity::zero)
                .append(child_field_info.quantity);
            did_change |= merge_sorted(
                &mut variable_info.fields.entry(field_name).or_default().types,
                &child_field_info.types,
                merge_scratch,
            );
        }

        did_change
    }
}

/// Verify that no supertype symbol has multi-step productions, which would
/// mean it can have more than one visible child.
fn validate_supertype_structure(
    result: &[VariableInfo],
    syntax_grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
    default_aliases: &AliasMap,
    inlines: &InlinedProductionMap,
    str_pool: &StrPool,
) -> VariableInfoResult<()> {
    let child_type_is_visible = |t: &ChildType| {
        variable_type_for_child_type(t, syntax_grammar, lexical_grammar) >= VariableType::Anonymous
    };

    for supertype_symbol in &syntax_grammar.supertype_symbols {
        let SymbolView::NonTerminal(supertype_index) = supertype_symbol.view() else {
            unreachable!();
        };
        let supertype_index = usize::from(supertype_index);
        if result[supertype_index].has_multi_step_production {
            let variable = &syntax_grammar.variables[supertype_index];
            // A production can expand to multiple nodes directly or through a hidden child.
            // In the latter case, include that child's name in the diagnostic.

            let mut hidden_child_name = None;
            'productions: for original_prod_id in syntax_grammar.variable_prod_ids(supertype_index)
            {
                #[expect(clippy::or_fun_call, reason = "`from_ref` is just a cast")]
                let production_ids = inlines
                    .fully_inlined_prod_ids(original_prod_id)
                    .unwrap_or(std::slice::from_ref(&original_prod_id));
                for &prod_id in production_ids {
                    if syntax_grammar.production(prod_id).steps.len() != 1 {
                        continue;
                    }
                    let step = syntax_grammar.production(prod_id).steps[0];
                    let child_symbol = step.symbol();
                    let child_type = step.child_type(default_aliases);
                    let child_is_hidden = !child_type_is_visible(&child_type)
                        && !syntax_grammar.supertype_symbols.contains(&child_symbol);
                    let hidden_child_index = match child_symbol.view() {
                        SymbolView::NonTerminal(index) if child_is_hidden => {
                            Some(usize::from(index))
                        }
                        _ => None,
                    };
                    hidden_child_name = hidden_child_index
                        .filter(|&index| result[index].has_multi_step_production)
                        .map(|index| {
                            str_pool
                                .resolve(syntax_grammar.variables[index].name)
                                .into()
                        });
                    if hidden_child_name.is_some() {
                        break 'productions;
                    }
                }
            }

            Err(VariableInfoError::InvalidSupertype(InvalidSupertypeError {
                supertype: str_pool.resolve(variable.name).to_string().into(),
                child: hidden_child_name,
            }))?;
        }
    }
    Ok(())
}

/// Remove hidden child types from supertype children lists, field type lists,
/// and children-without-fields lists, and drop fields that become empty.
fn strip_hidden_child_types(
    result: &mut [VariableInfo],
    syntax_grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
) {
    let child_type_is_visible = |t: &ChildType| {
        variable_type_for_child_type(t, syntax_grammar, lexical_grammar) >= VariableType::Anonymous
    };

    for supertype_symbol in &syntax_grammar.supertype_symbols {
        let SymbolView::NonTerminal(index) = supertype_symbol.view() else {
            unreachable!();
        };
        result[usize::from(index)]
            .children
            .types
            .retain(child_type_is_visible);
    }
    for variable_info in result.iter_mut() {
        for field_info in variable_info.fields.values_mut() {
            field_info.types.retain(child_type_is_visible);
        }
        variable_info.fields.retain(|_, v| !v.types.is_empty());
        variable_info
            .children_without_fields
            .types
            .retain(child_type_is_visible);
    }
}

fn get_aliases_by_symbol(
    syntax_grammar: &SyntaxGrammar,
    default_aliases: &AliasMap,
    inlines: &InlinedProductionMap,
) -> FxHashMap<Symbol, BTreeSet<Option<Alias>>> {
    let mut aliases_by_symbol = FxHashMap::default();
    for (symbol, &alias) in default_aliases {
        aliases_by_symbol.insert(*symbol, {
            let mut aliases = BTreeSet::new();
            aliases.insert(Some(alias));
            aliases
        });
    }
    for extra_symbol in &syntax_grammar.extra_symbols {
        if !default_aliases.contains_key(extra_symbol) {
            aliases_by_symbol
                .entry(*extra_symbol)
                .or_insert_with(BTreeSet::new)
                .insert(None);
        }
    }
    for i in 0..syntax_grammar.variables.len() {
        if syntax_grammar
            .variables_to_inline
            .contains(&Symbol::non_terminal(i))
        {
            continue;
        }
        for original_prod_id in syntax_grammar.variable_prod_ids(i) {
            #[expect(clippy::or_fun_call, reason = "`from_ref` is just a cast")]
            let production_ids = inlines
                .fully_inlined_prod_ids(original_prod_id)
                .unwrap_or(std::slice::from_ref(&original_prod_id));
            for &prod_id in production_ids {
                for step in syntax_grammar.production(prod_id).steps {
                    aliases_by_symbol
                        .entry(step.symbol())
                        .or_insert_with(BTreeSet::new)
                        .insert(
                            step.alias()
                                .as_ref()
                                .or_else(|| default_aliases.get(&step.symbol()))
                                .copied(),
                        );
                }
            }
        }
    }
    aliases_by_symbol.insert(
        Symbol::non_terminal(0),
        std::iter::once(&None).copied().collect(),
    );
    aliases_by_symbol
}

pub fn get_supertype_symbol_map(
    syntax_grammar: &SyntaxGrammar,
    variable_info: &[VariableInfo],
) -> BTreeMap<Symbol, Vec<ChildType>> {
    let mut supertype_symbol_map = BTreeMap::new();
    for (i, info) in variable_info.iter().enumerate() {
        let symbol = Symbol::non_terminal(i);
        if syntax_grammar.supertype_symbols.contains(&symbol) {
            let subtypes = info.children.types.clone();
            supertype_symbol_map.insert(symbol, subtypes);
        }
    }
    supertype_symbol_map
}

#[cfg(feature = "load")]
pub type SuperTypeCycleResult<T> = Result<T, SuperTypeCycleError>;

#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
pub struct SuperTypeCycleError {
    pub items: Box<[Box<str>]>,
}

impl std::fmt::Display for SuperTypeCycleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Dependency cycle detected in node types:")?;
        for (i, item) in self.items.iter().enumerate() {
            write!(f, " {item}")?;
            if i < self.items.len() - 1 {
                write!(f, ",")?;
            }
        }

        Ok(())
    }
}

#[cfg(feature = "load")]
pub fn generate_node_types_json(
    syntax_grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
    default_aliases: &AliasMap,
    variable_info: &[VariableInfo],
    inlines: &InlinedProductionMap,
    str_pool: &StrPool,
) -> SuperTypeCycleResult<String> {
    let nodes = generate_node_types(
        syntax_grammar,
        lexical_grammar,
        default_aliases,
        variable_info,
        inlines,
        str_pool,
    )?;

    Ok(serde_json::to_string_pretty(&SerializeWithPool {
        value: nodes.as_slice(),
        str_pool,
    })
    .unwrap())
}

#[cfg(feature = "load")]
fn generate_node_types(
    syntax_grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
    default_aliases: &AliasMap,
    variable_info: &[VariableInfo],
    inlines: &InlinedProductionMap,
    str_pool: &StrPool,
) -> SuperTypeCycleResult<Vec<NodeInfoJSON>> {
    let aliases_by_symbol = get_aliases_by_symbol(syntax_grammar, default_aliases, inlines);
    let extra_node_types =
        collect_extra_node_types(syntax_grammar, lexical_grammar, &aliases_by_symbol);

    let mut node_types_json = BTreeMap::new();
    let mut subtype_map = build_supertype_entries(
        &mut node_types_json,
        syntax_grammar,
        lexical_grammar,
        default_aliases,
        variable_info,
        str_pool,
        &extra_node_types,
    );
    build_regular_entries(
        &mut node_types_json,
        syntax_grammar,
        lexical_grammar,
        default_aliases,
        variable_info,
        str_pool,
        &aliases_by_symbol,
        &extra_node_types,
    );

    sort_subtype_map_topologically(&mut subtype_map, str_pool)?;
    apply_supertype_collapsing(&mut node_types_json, &subtype_map);

    build_token_entries(
        &mut node_types_json,
        syntax_grammar,
        lexical_grammar,
        &aliases_by_symbol,
        &extra_node_types,
    );

    let mut result = node_types_json.into_values().collect::<Vec<_>>();
    result.sort_unstable_by(|a, b| {
        b.subtypes
            .is_some()
            .cmp(&a.subtypes.is_some())
            .then_with(|| {
                let a_is_leaf = a.children.is_none() && a.fields.is_none();
                let b_is_leaf = b.children.is_none() && b.fields.is_none();
                a_is_leaf.cmp(&b_is_leaf)
            })
            .then_with(|| cmp_str_ids(a.kind, b.kind, str_pool))
            .then_with(|| a.named.cmp(&b.named))
    });
    Ok(result)
}

/// Convert a child type into its JSON representation, resolving any alias.
#[cfg(feature = "load")]
fn child_type_to_node_type(
    child_type: &ChildType,
    syntax_grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
    default_aliases: &AliasMap,
) -> NodeTypeRef {
    match child_type {
        ChildType::Aliased(alias) => NodeTypeRef {
            kind: alias.value,
            named: alias.is_named,
        },
        ChildType::Normal(symbol) if let Some(alias) = default_aliases.get(symbol) => NodeTypeRef {
            kind: alias.value,
            named: alias.is_named,
        },
        ChildType::Normal(symbol) => match symbol.view() {
            SymbolView::NonTerminal(index) => {
                let variable = &syntax_grammar.variables[usize::from(index)];
                NodeTypeRef {
                    kind: variable.name,
                    named: variable.kind != VariableType::Anonymous,
                }
            }
            SymbolView::Terminal(index) => {
                let variable = &lexical_grammar.variables[usize::from(index)];
                NodeTypeRef {
                    kind: variable.name,
                    named: variable.kind != VariableType::Anonymous,
                }
            }
            SymbolView::External(index) => {
                let variable = &syntax_grammar.external_tokens[usize::from(index)];
                NodeTypeRef {
                    kind: variable.name,
                    named: variable.kind != VariableType::Anonymous,
                }
            }
            SymbolView::End | SymbolView::EndOfNonTerminalExtra => {
                panic!("Unexpected symbol type")
            }
        },
    }
}

/// Merge a field's computed info into its JSON representation. No types
/// means the field is absent from this rule, so it can't be required.
#[cfg(feature = "load")]
fn populate_field_info_json(
    json: &mut FieldInfoJSON,
    info: &FieldInfo,
    syntax_grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
    default_aliases: &AliasMap,
    str_pool: &StrPool,
) {
    if info.types.is_empty() {
        json.required = false;
    } else {
        json.multiple |= info.quantity.multiple;
        json.required &= info.quantity.required;
        json.types.extend(
            info.types.iter().map(|t| {
                child_type_to_node_type(t, syntax_grammar, lexical_grammar, default_aliases)
            }),
        );
        sort_node_type_refs(&mut json.types, str_pool);
        json.types.dedup();
    }
}

/// Collect every node identity an `extra` symbol can appear under, including aliases.
#[cfg(feature = "load")]
fn collect_extra_node_types(
    syntax_grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
    aliases_by_symbol: &FxHashMap<Symbol, BTreeSet<Option<Alias>>>,
) -> FxHashSet<NodeTypeRef> {
    let empty = BTreeSet::new();
    syntax_grammar
        .extra_symbols
        .iter()
        .flat_map(|symbol| {
            aliases_by_symbol
                .get(symbol)
                .unwrap_or(&empty)
                .iter()
                .map(|alias| {
                    let (kind, variable_type) = alias.as_ref().map_or_else(
                        || match symbol.view() {
                            SymbolView::NonTerminal(index) => {
                                let variable =
                                    &syntax_grammar.variables[usize::from(index)];
                                (&variable.name, variable.kind)
                            }
                            SymbolView::Terminal(index) => {
                                let variable =
                                    &lexical_grammar.variables[usize::from(index)];
                                (&variable.name, variable.kind)
                            }
                            SymbolView::External(index) => {
                                let variable = &syntax_grammar.external_tokens
                                    [usize::from(index)];
                                (&variable.name, variable.kind)
                            }
                            // `eof()` in an extra is rejected during lexical separator expansion, so
                            // `End` cannot reach `SyntaxGrammar::extra_symbols`.
                            SymbolView::End
                            // Lookahead marker that `build_parse_table` inserts for nonterminal
                            // extras _after_ this pass runs.
                            | SymbolView::EndOfNonTerminalExtra => unreachable!(),
                        },
                        |alias| (&alias.value, alias.kind()),
                    );
                    NodeTypeRef {
                        kind: *kind,
                        named: variable_type != VariableType::Anonymous,
                    }
                })
        })
        .collect()
}

/// Add one JSON entry per supertype and build the supertype-to-subtypes map.
#[cfg(feature = "load")]
fn build_supertype_entries(
    node_types_json: &mut BTreeMap<NodeTypeRef, NodeInfoJSON>,
    syntax_grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
    default_aliases: &AliasMap,
    variable_info: &[VariableInfo],
    str_pool: &StrPool,
    extra_node_types: &FxHashSet<NodeTypeRef>,
) -> Vec<(NodeTypeRef, Vec<NodeTypeRef>)> {
    let mut subtype_map = Vec::new();
    for (i, info) in variable_info.iter().enumerate() {
        let symbol = Symbol::non_terminal(i);
        if !syntax_grammar.supertype_symbols.contains(&symbol) {
            continue;
        }
        let variable = &syntax_grammar.variables[i];
        let node_type = NodeTypeRef {
            kind: variable.name,
            named: true,
        };
        let node_type_json = node_types_json
            .entry(node_type)
            .or_insert_with(|| NodeInfoJSON {
                kind: variable.name,
                named: true,
                root: false,
                extra: extra_node_types.contains(&node_type),
                fields: None,
                children: None,
                subtypes: None,
            });
        let mut subtypes = info
            .children
            .types
            .iter()
            .map(|t| child_type_to_node_type(t, syntax_grammar, lexical_grammar, default_aliases))
            .collect::<Vec<_>>();
        sort_node_type_refs(&mut subtypes, str_pool);
        subtypes.dedup();
        let supertype = NodeTypeRef {
            kind: node_type_json.kind,
            named: true,
        };

        // We only add to the subtype map if there are visible subtypes.
        // A supertype may have zero subtypes if its children are all
        // hidden (e.g., wrapping a hidden external token).
        if !subtypes.is_empty() {
            subtype_map.push((supertype, subtypes.clone()));
        }
        node_type_json.subtypes = Some(subtypes);
    }
    subtype_map
}

/// Add JSON entries for visible non-supertype rules and aliased supertypes (treated
/// as regular, concrete nodes), merged into every regular name they can appear under.
#[cfg(feature = "load")]
#[expect(
    clippy::too_many_arguments,
    reason = "all parameters are required to build the entries"
)]
fn build_regular_entries(
    node_types_json: &mut BTreeMap<NodeTypeRef, NodeInfoJSON>,
    syntax_grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
    default_aliases: &AliasMap,
    variable_info: &[VariableInfo],
    str_pool: &StrPool,
    aliases_by_symbol: &FxHashMap<Symbol, BTreeSet<Option<Alias>>>,
    extra_node_types: &FxHashSet<NodeTypeRef>,
) {
    let empty = BTreeSet::new();
    for (i, info) in variable_info.iter().enumerate() {
        let symbol = Symbol::non_terminal(i);
        // Inlined symbols don't have their own node-types entries.
        if syntax_grammar.variables_to_inline.contains(&symbol) {
            continue;
        }
        let is_supertype = syntax_grammar.supertype_symbols.contains(&symbol);
        let variable = &syntax_grammar.variables[i];

        // If a rule is aliased under multiple names, then its information
        // contributes to multiple entries in the final JSON.
        for alias in aliases_by_symbol.get(&symbol).unwrap_or(&empty) {
            // The canonical supertype is emitted separately with its subtypes.
            // An alias of that supertype is treated as a regular, visible node
            // and handled here.
            if is_supertype && alias.is_none() {
                continue;
            }
            let (kind, is_named) = if let Some(alias) = alias {
                (&alias.value, alias.is_named)
            } else if variable.kind.is_visible() {
                (&variable.name, variable.kind == VariableType::Named)
            } else {
                continue;
            };

            // There may already be an entry with this node identity, because multiple
            // rules may be aliased with the same name and namedness.
            let mut node_type_existed = true;
            let node_type = NodeTypeRef {
                kind: *kind,
                named: is_named,
            };
            let node_type_json = node_types_json.entry(node_type).or_insert_with(|| {
                node_type_existed = false;
                NodeInfoJSON {
                    kind: *kind,
                    named: is_named,
                    root: i == 0,
                    extra: extra_node_types.contains(&node_type),
                    fields: Some(BTreeMap::new()),
                    children: None,
                    subtypes: None,
                }
            });

            let fields_json = node_type_json.fields.as_mut().unwrap();
            for (new_field, field_info) in &info.fields {
                let field_json = fields_json.entry(*new_field).or_insert_with(|| {
                    // If another rule is aliased with the same node identity, and
                    // does *not* have this field, then this field cannot be required.
                    let mut field_json = FieldInfoJSON::default();
                    if node_type_existed {
                        field_json.required = false;
                    }
                    field_json
                });
                populate_field_info_json(
                    field_json,
                    field_info,
                    syntax_grammar,
                    lexical_grammar,
                    default_aliases,
                    str_pool,
                );
            }

            // If another rule is aliased with the same node identity, any fields
            // that aren't present in this cannot be required.
            for (existing_field, field_json) in fields_json.iter_mut() {
                if !info.fields.contains_key(existing_field) {
                    field_json.required = false;
                }
            }

            populate_field_info_json(
                node_type_json
                    .children
                    .get_or_insert_with(FieldInfoJSON::default),
                &info.children_without_fields,
                syntax_grammar,
                lexical_grammar,
                default_aliases,
                str_pool,
            );
        }
    }
}

/// Sort the subtype map topologically so that subtypes are listed before
/// their supertypes.
#[cfg(feature = "load")]
fn sort_subtype_map_topologically(
    subtype_map: &mut [(NodeTypeRef, Vec<NodeTypeRef>)],
    str_pool: &StrPool,
) -> SuperTypeCycleResult<()> {
    let mut in_degree: FxHashMap<NodeTypeRef, usize> = FxHashMap::default();
    let mut dependents: FxHashMap<NodeTypeRef, Vec<NodeTypeRef>> = FxHashMap::default();
    for (supertype, subtypes) in subtype_map.iter() {
        in_degree.entry(*supertype).or_insert(0);
        for &subtype in subtypes {
            in_degree.entry(subtype).or_insert(0);
            *in_degree.entry(*supertype).or_insert(0) += 1;
            dependents.entry(subtype).or_default().push(*supertype);
        }
    }

    let mut ready: Vec<NodeTypeRef> = in_degree
        .iter()
        .filter_map(|(&node, &deg)| (deg == 0).then_some(node))
        .collect();
    let mut next_ready = Vec::new();
    let mut rank_by_node: FxHashMap<NodeTypeRef, usize> = FxHashMap::default();

    while rank_by_node.len() < in_degree.len() {
        if ready.is_empty() {
            let mut items: Vec<Box<str>> = in_degree
                .iter()
                .filter(|&(_, &deg)| deg > 0)
                .map(|(&node, _)| str_pool.resolve(node.kind).into())
                .collect();
            items.sort();
            return Err(SuperTypeCycleError {
                items: items.into(),
            });
        }

        sort_node_type_refs(&mut ready, str_pool);
        next_ready.clear();
        for &node in &ready {
            let rank = rank_by_node.len();
            rank_by_node.insert(node, rank);
            if let Some(deps) = dependents.get(&node) {
                for &dep in deps {
                    let deg = in_degree.get_mut(&dep).unwrap();
                    *deg -= 1;
                    if *deg == 0 {
                        next_ready.push(dep);
                    }
                }
            }
        }
        std::mem::swap(&mut ready, &mut next_ready);
    }

    subtype_map.sort_by_key(|(supertype, _)| rank_by_node[supertype]);
    Ok(())
}

/// Collapse a supertype's subtypes into the supertype itself in child and
/// field type lists.
#[cfg(feature = "load")]
fn apply_supertype_collapsing(
    node_types_json: &mut BTreeMap<NodeTypeRef, NodeInfoJSON>,
    subtype_map: &[(NodeTypeRef, Vec<NodeTypeRef>)],
) {
    for node_type_json in node_types_json.values_mut() {
        if node_type_json
            .children
            .as_ref()
            .is_some_and(|c| c.types.is_empty())
        {
            node_type_json.children = None;
        }

        if let Some(children) = &mut node_type_json.children {
            process_supertypes(children, subtype_map);
        }
        if let Some(fields) = &mut node_type_json.fields {
            for field_info in fields.values_mut() {
                process_supertypes(field_info, subtype_map);
            }
        }
    }
}

/// Add JSON entries for visible tokens.
#[cfg(feature = "load")]
fn build_token_entries(
    node_types_json: &mut BTreeMap<NodeTypeRef, NodeInfoJSON>,
    syntax_grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
    aliases_by_symbol: &FxHashMap<Symbol, BTreeSet<Option<Alias>>>,
    extra_node_types: &FxHashSet<NodeTypeRef>,
) {
    let empty = BTreeSet::new();

    let regular_tokens = lexical_grammar
        .variables
        .iter()
        .enumerate()
        .flat_map(|(i, variable)| {
            aliases_by_symbol
                .get(&Symbol::terminal(i))
                .unwrap_or(&empty)
                .iter()
                .map(move |alias| {
                    alias
                        .as_ref()
                        .map_or((&variable.name, variable.kind), |alias| {
                            (&alias.value, alias.kind())
                        })
                })
        });
    let external_tokens =
        syntax_grammar
            .external_tokens
            .iter()
            .enumerate()
            .flat_map(|(i, token)| {
                aliases_by_symbol
                    .get(&Symbol::external(i))
                    .unwrap_or(&empty)
                    .iter()
                    .map(move |alias| {
                        alias.as_ref().map_or((&token.name, token.kind), |alias| {
                            (&alias.value, alias.kind())
                        })
                    })
            });

    for (&name, kind) in regular_tokens.chain(external_tokens) {
        match kind {
            VariableType::Named | VariableType::Anonymous => {
                let named = kind == VariableType::Named;
                let node_type = NodeTypeRef { kind: name, named };
                node_types_json
                    .entry(node_type)
                    .and_modify(|node_type_json| {
                        // This token is a leaf appearance of an existing node identity,
                        // so children and fields from other appearances are optional.
                        if let Some(children) = &mut node_type_json.children {
                            children.required = false;
                        }
                        if let Some(fields) = &mut node_type_json.fields {
                            for field in fields.values_mut() {
                                field.required = false;
                            }
                        }
                    })
                    .or_insert_with(|| NodeInfoJSON {
                        kind: name,
                        named,
                        root: false,
                        extra: extra_node_types.contains(&node_type),
                        fields: None,
                        children: None,
                        subtypes: None,
                    });
            }
            _ => {}
        }
    }
}

#[cfg(feature = "load")]
fn process_supertypes(info: &mut FieldInfoJSON, subtype_map: &[(NodeTypeRef, Vec<NodeTypeRef>)]) {
    for (supertype, subtypes) in subtype_map {
        if info.types.contains(supertype) {
            info.types.retain(|t| !subtypes.contains(t));
        }
    }
}

/// Determine the visibility of a child type in the node-types output.
///
/// Priority chain: aliases override everything, then supertypes are always
/// `Named`, inlined rules are always `Hidden`, and everything else falls
/// back to the variable's declared kind. A symbol is never both a supertype
/// and inlined, since `intern_symbols` drops the supertype of such rules.
fn variable_type_for_child_type(
    child_type: &ChildType,
    syntax_grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
) -> VariableType {
    match child_type {
        ChildType::Aliased(alias) => alias.kind(),
        ChildType::Normal(symbol) => {
            let is_supertype = syntax_grammar.supertype_symbols.contains(symbol);
            let is_inline = syntax_grammar.variables_to_inline.contains(symbol);
            debug_assert!(
                !(is_supertype && is_inline),
                "symbol {symbol:?} is both a supertype and inlined"
            );
            if is_supertype {
                VariableType::Named
            } else if is_inline {
                VariableType::Hidden
            } else {
                match symbol.view() {
                    SymbolView::NonTerminal(index) => {
                        syntax_grammar.variables[usize::from(index)].kind
                    }
                    SymbolView::Terminal(index) => {
                        lexical_grammar.variables[usize::from(index)].kind
                    }
                    SymbolView::External(index) => {
                        syntax_grammar.external_tokens[usize::from(index)].kind
                    }
                    SymbolView::End | SymbolView::EndOfNonTerminalExtra => VariableType::Hidden,
                }
            }
        }
    }
}

#[inline]
fn insert_sorted<T: Clone + Ord>(vec: &mut Vec<T>, value: &T) -> bool {
    if let Some(last) = vec.last() {
        match value.cmp(last) {
            std::cmp::Ordering::Greater => {
                vec.push(value.clone());
                return true;
            }
            std::cmp::Ordering::Equal => return false,
            std::cmp::Ordering::Less => {}
        }
    } else {
        vec.push(value.clone());
        return true;
    }
    if let Err(i) = vec.binary_search(value) {
        vec.insert(i, value.clone());
        true
    } else {
        false
    }
}

/// Merge two sorted slices (`vec` and `other`) into `vec`, returning whether any
/// element from `other` was newly added.
fn merge_sorted<T: Clone + Ord>(vec: &mut Vec<T>, other: &[T], scratch: &mut Vec<T>) -> bool {
    if other.is_empty() {
        return false;
    }
    if vec.is_empty() {
        vec.extend_from_slice(other);
        return true;
    }
    let mut i = 0;
    let mut j = 0;
    while i < vec.len() && j < other.len() {
        match vec[i].cmp(&other[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Equal => {
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Greater => break,
        }
    }
    if j == other.len() {
        return false;
    }
    scratch.clear();
    scratch.reserve(vec.len() + (other.len() - j));
    scratch.extend_from_slice(&vec[..i]);
    while i < vec.len() && j < other.len() {
        match vec[i].cmp(&other[j]) {
            std::cmp::Ordering::Less => {
                scratch.push(vec[i].clone());
                i += 1;
            }
            std::cmp::Ordering::Equal => {
                scratch.push(vec[i].clone());
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Greater => {
                scratch.push(other[j].clone());
                j += 1;
            }
        }
    }
    scratch.extend_from_slice(&vec[i..]);
    scratch.extend_from_slice(&other[j..]);
    std::mem::swap(vec, scratch);
    scratch.clear();
    true
}

#[cfg(feature = "load")]
fn cmp_str_ids(a: StrId, b: StrId, str_pool: &StrPool) -> std::cmp::Ordering {
    str_pool.resolve(a).cmp(str_pool.resolve(b))
}

#[cfg(feature = "load")]
fn sort_node_type_refs(types: &mut [NodeTypeRef], str_pool: &StrPool) {
    types.sort_unstable_by(|a, b| {
        cmp_str_ids(a.kind, b.kind, str_pool).then_with(|| a.named.cmp(&b.named))
    });
}

#[cfg(feature = "load")]
struct SerializeWithPool<'a, T: ?Sized> {
    value: &'a T,
    str_pool: &'a StrPool,
}

#[cfg(feature = "load")]
impl Serialize for SerializeWithPool<'_, [NodeInfoJSON]> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.value.len()))?;
        for node in self.value {
            seq.serialize_element(&SerializeWithPool {
                value: node,
                str_pool: self.str_pool,
            })?;
        }
        seq.end()
    }
}

#[cfg(feature = "load")]
impl Serialize for SerializeWithPool<'_, NodeTypeRef> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("NodeTypeRef", 2)?;
        state.serialize_field("type", self.str_pool.resolve(self.value.kind))?;
        state.serialize_field("named", &self.value.named)?;
        state.end()
    }
}

#[cfg(feature = "load")]
impl Serialize for SerializeWithPool<'_, [NodeTypeRef]> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.value.len()))?;
        for node_type in self.value {
            seq.serialize_element(&SerializeWithPool {
                value: node_type,
                str_pool: self.str_pool,
            })?;
        }
        seq.end()
    }
}

#[cfg(feature = "load")]
impl Serialize for SerializeWithPool<'_, FieldInfoJSON> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("FieldInfo", 3)?;
        state.serialize_field("multiple", &self.value.multiple)?;
        state.serialize_field("required", &self.value.required)?;
        state.serialize_field(
            "types",
            &SerializeWithPool {
                value: self.value.types.as_slice(),
                str_pool: self.str_pool,
            },
        )?;
        state.end()
    }
}

#[cfg(feature = "load")]
impl Serialize for SerializeWithPool<'_, NodeFields> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut fields = self.value.iter().collect::<Vec<_>>();
        fields.sort_unstable_by(|(a, _), (b, _)| cmp_str_ids(**a, **b, self.str_pool));

        let mut map = serializer.serialize_map(Some(fields.len()))?;
        for (name, field_info) in fields {
            map.serialize_entry(
                self.str_pool.resolve(*name),
                &SerializeWithPool {
                    value: field_info,
                    str_pool: self.str_pool,
                },
            )?;
        }
        map.end()
    }
}

#[cfg(feature = "load")]
impl Serialize for SerializeWithPool<'_, NodeInfoJSON> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let node = self.value;
        let field_count = 2
            + usize::from(node.root)
            + usize::from(node.extra)
            + usize::from(node.fields.is_some())
            + usize::from(node.children.is_some())
            + usize::from(node.subtypes.is_some());

        let mut state = serializer.serialize_struct("NodeInfo", field_count)?;
        state.serialize_field("type", self.str_pool.resolve(node.kind))?;
        state.serialize_field("named", &node.named)?;

        if node.root {
            state.serialize_field("root", &node.root)?;
        }
        if node.extra {
            state.serialize_field("extra", &node.extra)?;
        }
        if let Some(fields) = &node.fields {
            state.serialize_field(
                "fields",
                &SerializeWithPool {
                    value: fields,
                    str_pool: self.str_pool,
                },
            )?;
        }
        if let Some(children) = &node.children {
            state.serialize_field(
                "children",
                &SerializeWithPool {
                    value: children,
                    str_pool: self.str_pool,
                },
            )?;
        }
        if let Some(subtypes) = &node.subtypes {
            state.serialize_field(
                "subtypes",
                &SerializeWithPool {
                    value: subtypes.as_slice(),
                    str_pool: self.str_pool,
                },
            )?;
        }

        state.end()
    }
}

#[cfg(all(test, feature = "load"))]
mod tests {
    use super::*;
    use crate::{
        grammars::{
            InputGrammar, LexicalVariable, Production, ProductionStep, SyntaxVariable, Variable,
        },
        nfa::NfaStateId,
        prepare_grammar::{PreparedGrammar, prepare_grammar},
        rules::{Alias, Precedence, Rule, RuleId, RulePool},
        strpool::StrPool,
    };

    #[test]
    fn test_node_types_simple() {
        let mut pool = RulePool::default();
        let v1 = {
            let f1 = {
                let v2 = named(&mut pool, "v2");
                field(&mut pool, "f1", v2)
            };
            let f2 = {
                let semi = string(&mut pool, ";");
                field(&mut pool, "f2", semi)
            };
            pool.seq(&[f1, f2])
        };
        let v2 = string(&mut pool, "x");
        let v3 = string(&mut pool, "y");

        let v1_name = pool.intern("v1");
        let v2_name = pool.intern("v2");
        let semicolon = pool.intern(";");
        let f1_name = pool.intern("f1");
        let f2_name = pool.intern("f2");
        let node_types = get_node_types(InputGrammar {
            variables: vec![
                Variable {
                    name: pool.intern("v1"),
                    root: v1,
                },
                Variable {
                    name: pool.intern("v2"),
                    root: v2,
                },
                // This rule is not reachable from the start symbol
                // so it won't be present in the node_types
                Variable {
                    name: pool.intern("v3"),
                    root: v3,
                },
            ],
            pool,
            ..Default::default()
        })
        .unwrap();

        assert_eq!(node_types.len(), 3);

        assert_eq!(
            node_types[0],
            NodeInfoJSON {
                kind: v1_name,
                named: true,
                root: true,
                extra: false,
                subtypes: None,
                children: None,
                fields: Some(
                    vec![
                        (
                            f1_name,
                            FieldInfoJSON {
                                multiple: false,
                                required: true,
                                types: vec![NodeTypeRef {
                                    kind: v2_name,
                                    named: true,
                                }]
                            }
                        ),
                        (
                            f2_name,
                            FieldInfoJSON {
                                multiple: false,
                                required: true,
                                types: vec![NodeTypeRef {
                                    kind: semicolon,
                                    named: false,
                                }]
                            }
                        ),
                    ]
                    .into_iter()
                    .collect()
                )
            }
        );
        assert_eq!(
            node_types[1],
            NodeInfoJSON {
                kind: semicolon,
                named: false,
                root: false,
                extra: false,
                subtypes: None,
                children: None,
                fields: None
            }
        );
        assert_eq!(
            node_types[2],
            NodeInfoJSON {
                kind: v2_name,
                named: true,
                root: false,
                extra: false,
                subtypes: None,
                children: None,
                fields: None
            }
        );
    }

    #[test]
    fn test_node_types_simple_extras() {
        let mut pool = RulePool::default();
        let v1 = {
            let f1 = {
                let v2 = named(&mut pool, "v2");
                field(&mut pool, "f1", v2)
            };
            let f2 = {
                let semi = string(&mut pool, ";");
                field(&mut pool, "f2", semi)
            };
            pool.seq(&[f1, f2])
        };
        let v2 = string(&mut pool, "x");
        let v3 = string(&mut pool, "y");
        let extra = named(&mut pool, "v3");
        let v1_name = pool.intern("v1");
        let v2_name = pool.intern("v2");
        let v3_name = pool.intern("v3");
        let semicolon = pool.intern(";");
        let f1_name = pool.intern("f1");
        let f2_name = pool.intern("f2");
        let node_types = get_node_types(InputGrammar {
            extra_roots: vec![extra],
            variables: vec![
                Variable {
                    name: pool.intern("v1"),
                    root: v1,
                },
                Variable {
                    name: pool.intern("v2"),
                    root: v2,
                },
                // This rule is not reachable from the start symbol, but
                // it is reachable from the 'extra_symbols' so it
                // should be present in the node_types.
                // But because it's only a literal, it will get replaced by
                // a lexical variable.
                Variable {
                    name: pool.intern("v3"),
                    root: v3,
                },
            ],
            pool,
            ..Default::default()
        })
        .unwrap();

        assert_eq!(node_types.len(), 4);

        assert_eq!(
            node_types[0],
            NodeInfoJSON {
                kind: v1_name,
                named: true,
                root: true,
                extra: false,
                subtypes: None,
                children: None,
                fields: Some(
                    vec![
                        (
                            f1_name,
                            FieldInfoJSON {
                                multiple: false,
                                required: true,
                                types: vec![NodeTypeRef {
                                    kind: v2_name,
                                    named: true,
                                }]
                            }
                        ),
                        (
                            f2_name,
                            FieldInfoJSON {
                                multiple: false,
                                required: true,
                                types: vec![NodeTypeRef {
                                    kind: semicolon,
                                    named: false,
                                }]
                            }
                        ),
                    ]
                    .into_iter()
                    .collect()
                )
            }
        );
        assert_eq!(
            node_types[1],
            NodeInfoJSON {
                kind: semicolon,
                named: false,
                root: false,
                extra: false,
                subtypes: None,
                children: None,
                fields: None
            }
        );
        assert_eq!(
            node_types[2],
            NodeInfoJSON {
                kind: v2_name,
                named: true,
                root: false,
                extra: false,
                subtypes: None,
                children: None,
                fields: None
            }
        );
        assert_eq!(
            node_types[3],
            NodeInfoJSON {
                kind: v3_name,
                named: true,
                root: false,
                extra: true,
                subtypes: None,
                children: None,
                fields: None
            }
        );
    }

    #[test]
    fn test_node_types_deeper_extras() {
        let mut pool = RulePool::default();
        let v1 = {
            let f1 = {
                let v2 = named(&mut pool, "v2");
                field(&mut pool, "f1", v2)
            };
            let f2 = {
                let semi = string(&mut pool, ";");
                field(&mut pool, "f2", semi)
            };
            pool.seq(&[f1, f2])
        };
        let v2 = string(&mut pool, "x");
        let v3 = {
            let y = string(&mut pool, "y");
            let z = {
                let z = string(&mut pool, "z");
                pool.repeat(z)
            };
            pool.seq(&[y, z])
        };
        let extra = named(&mut pool, "v3");
        let v1_name = pool.intern("v1");
        let v2_name = pool.intern("v2");
        let v3_name = pool.intern("v3");
        let semicolon = pool.intern(";");
        let f1_name = pool.intern("f1");
        let f2_name = pool.intern("f2");
        let node_types = get_node_types(InputGrammar {
            extra_roots: vec![extra],
            variables: vec![
                Variable {
                    name: pool.intern("v1"),
                    root: v1,
                },
                Variable {
                    name: pool.intern("v2"),
                    root: v2,
                },
                // This rule is not reachable from the start symbol, but
                // it is reachable from the 'extra_symbols' so it
                // should be present in the node_types.
                // Because it is not just a literal, it won't get replaced
                // by a lexical variable.
                Variable {
                    name: pool.intern("v3"),
                    root: v3,
                },
            ],
            pool,
            ..Default::default()
        })
        .unwrap();

        assert_eq!(node_types.len(), 6);

        assert_eq!(
            node_types[0],
            NodeInfoJSON {
                kind: v1_name,
                named: true,
                root: true,
                extra: false,
                subtypes: None,
                children: None,
                fields: Some(
                    vec![
                        (
                            f1_name,
                            FieldInfoJSON {
                                multiple: false,
                                required: true,
                                types: vec![NodeTypeRef {
                                    kind: v2_name,
                                    named: true,
                                }]
                            }
                        ),
                        (
                            f2_name,
                            FieldInfoJSON {
                                multiple: false,
                                required: true,
                                types: vec![NodeTypeRef {
                                    kind: semicolon,
                                    named: false,
                                }]
                            }
                        ),
                    ]
                    .into_iter()
                    .collect()
                )
            }
        );
        assert_eq!(
            node_types[1],
            NodeInfoJSON {
                kind: v3_name,
                named: true,
                root: false,
                extra: true,
                subtypes: None,
                children: None,
                fields: Some(NodeFields::default())
            }
        );
        assert_eq!(
            node_types[2],
            NodeInfoJSON {
                kind: semicolon,
                named: false,
                root: false,
                extra: false,
                subtypes: None,
                children: None,
                fields: None
            }
        );
        assert_eq!(
            node_types[3],
            NodeInfoJSON {
                kind: v2_name,
                named: true,
                root: false,
                extra: false,
                subtypes: None,
                children: None,
                fields: None
            }
        );
    }

    #[test]
    fn test_node_types_with_supertypes() {
        let mut pool = RulePool::default();
        let v1 = {
            let inner = named(&mut pool, "_v2");
            field(&mut pool, "f1", inner)
        };
        let v2 = {
            let (a, b, c) = (
                named(&mut pool, "v3"),
                named(&mut pool, "v4"),
                string(&mut pool, "*"),
            );
            pool.choice(&[a, b, c])
        };
        let v3 = string(&mut pool, "x");
        let v4 = string(&mut pool, "y");
        let v1_name = pool.intern("v1");
        let v2_name = pool.intern("_v2");
        let v3_name = pool.intern("v3");
        let v4_name = pool.intern("v4");
        let asterisk = pool.intern("*");
        let f1_name = pool.intern("f1");
        let node_types = get_node_types(InputGrammar {
            supertype_names: vec![pool.intern("_v2")],
            variables: vec![
                Variable {
                    name: pool.intern("v1"),
                    root: v1,
                },
                Variable {
                    name: pool.intern("_v2"),
                    root: v2,
                },
                Variable {
                    name: pool.intern("v3"),
                    root: v3,
                },
                Variable {
                    name: pool.intern("v4"),
                    root: v4,
                },
            ],
            pool,
            ..Default::default()
        })
        .unwrap();

        assert_eq!(
            node_types[0],
            NodeInfoJSON {
                kind: v2_name,
                named: true,
                root: false,
                extra: false,
                fields: None,
                children: None,
                subtypes: Some(vec![
                    NodeTypeRef {
                        kind: asterisk,
                        named: false,
                    },
                    NodeTypeRef {
                        kind: v3_name,
                        named: true,
                    },
                    NodeTypeRef {
                        kind: v4_name,
                        named: true,
                    },
                ]),
            }
        );
        assert_eq!(
            node_types[1],
            NodeInfoJSON {
                kind: v1_name,
                named: true,
                root: true,
                extra: false,
                subtypes: None,
                children: None,
                fields: Some(
                    vec![(
                        f1_name,
                        FieldInfoJSON {
                            multiple: false,
                            required: true,
                            types: vec![NodeTypeRef {
                                kind: v2_name,
                                named: true,
                            }]
                        }
                    ),]
                    .into_iter()
                    .collect()
                )
            }
        );
    }

    #[test]
    fn test_node_types_with_aliased_supertype() {
        let mut pool = RulePool::default();
        let expression = named(&mut pool, "_expression");
        let document = alias(&mut pool, expression, "expression_target", true);
        let expression = named(&mut pool, "identifier");
        let identifier = pattern(&mut pool, "[a-z]+");
        let expression_name = pool.intern("_expression");
        let expression_target_name = pool.intern("expression_target");
        let identifier_name = pool.intern("identifier");
        let node_types = get_node_types(InputGrammar {
            supertype_names: vec![expression_name],
            variables: vec![
                Variable {
                    name: pool.intern("document"),
                    root: document,
                },
                Variable {
                    name: expression_name,
                    root: expression,
                },
                Variable {
                    name: identifier_name,
                    root: identifier,
                },
            ],
            pool,
            ..Default::default()
        })
        .unwrap();

        let alias = node_types
            .iter()
            .find(|node_type| node_type.kind == expression_target_name)
            .expect("the aliased supertype should have its own node-types entry");
        assert!(alias.named);
        assert!(alias.subtypes.is_none());
        assert_eq!(
            alias.children.as_ref().unwrap().types,
            [NodeTypeRef {
                kind: identifier_name,
                named: true,
            }]
        );
    }

    #[test]
    fn test_node_types_distinguish_named_and_anonymous_aliases() {
        let mut pool = RulePool::default();
        let node = named(&mut pool, "_node");
        let named_alias = alias(&mut pool, node, "same", true);
        let anonymous_alias = alias(&mut pool, node, "same", false);
        let document = pool.choice(&[named_alias, anonymous_alias]);
        let node = {
            let value = named(&mut pool, "value");
            let suffix = string(&mut pool, "!");
            pool.seq(&[value, suffix])
        };
        let value = pattern(&mut pool, "[a-z]+");
        let same_name = pool.intern("same");
        let node_types = get_node_types(InputGrammar {
            variables: vec![
                Variable {
                    name: pool.intern("document"),
                    root: document,
                },
                Variable {
                    name: pool.intern("_node"),
                    root: node,
                },
                Variable {
                    name: pool.intern("value"),
                    root: value,
                },
            ],
            pool,
            ..Default::default()
        })
        .unwrap();

        let named = node_types
            .iter()
            .filter(|node_type| node_type.kind == same_name)
            .map(|node_type| node_type.named)
            .collect::<Vec<_>>();
        assert_eq!(named, [false, true]);
    }

    #[test]
    fn test_node_types_merge_anonymous_node_and_token_aliases() {
        let mut pool = RulePool::default();
        let node = named(&mut pool, "_node");
        let node = alias(&mut pool, node, "same", false);
        let token = string(&mut pool, "!");
        let token = alias(&mut pool, token, "same", false);
        let document = pool.choice(&[node, token]);
        let node = {
            let (value1, value2) = (named(&mut pool, "value"), named(&mut pool, "value"));
            let suffix = string(&mut pool, "?");
            pool.seq(&[value1, value2, suffix])
        };
        let value = pattern(&mut pool, "[a-z]+");
        let same_name = pool.intern("same");
        let value_name = pool.intern("value");
        let node_types = get_node_types(InputGrammar {
            variables: vec![
                Variable {
                    name: pool.intern("document"),
                    root: document,
                },
                Variable {
                    name: pool.intern("_node"),
                    root: node,
                },
                Variable {
                    name: value_name,
                    root: value,
                },
            ],
            pool,
            ..Default::default()
        })
        .unwrap();

        let aliases = node_types
            .iter()
            .filter(|node_type| node_type.kind == same_name && !node_type.named)
            .collect::<Vec<_>>();
        assert_eq!(aliases.len(), 1);
        let children = aliases[0].children.as_ref().unwrap();
        assert!(children.multiple);
        assert!(!children.required);
        assert_eq!(
            children.types,
            [NodeTypeRef {
                kind: value_name,
                named: true,
            }]
        );
    }

    #[test]
    fn test_node_types_distinguish_extra_metadata_by_namedness() {
        let mut pool = RulePool::default();
        let node = named(&mut pool, "_node");
        let node = alias(&mut pool, node, "same", false);
        let extra = named(&mut pool, "_extra");
        let extra_alias = alias(&mut pool, extra, "same", true);
        let document = pool.choice(&[node, extra_alias]);
        let node = {
            let value = named(&mut pool, "value");
            let suffix = string(&mut pool, "?");
            pool.seq(&[value, suffix])
        };
        let extra_rule = {
            let prefix = string(&mut pool, "#");
            let value = named(&mut pool, "extra_value");
            pool.seq(&[prefix, value])
        };
        let value = pattern(&mut pool, "[a-z]+");
        let extra_value = pattern(&mut pool, "[A-Z]+");
        let same_name = pool.intern("same");
        let node_types = get_node_types(InputGrammar {
            extra_roots: vec![extra],
            variables: vec![
                Variable {
                    name: pool.intern("document"),
                    root: document,
                },
                Variable {
                    name: pool.intern("_node"),
                    root: node,
                },
                Variable {
                    name: pool.intern("_extra"),
                    root: extra_rule,
                },
                Variable {
                    name: pool.intern("value"),
                    root: value,
                },
                Variable {
                    name: pool.intern("extra_value"),
                    root: extra_value,
                },
            ],
            pool,
            ..Default::default()
        })
        .unwrap();

        let mut aliases = node_types
            .iter()
            .filter(|node_type| node_type.kind == same_name)
            .collect::<Vec<_>>();
        aliases.sort_unstable_by_key(|node_type| node_type.named);
        assert_eq!(aliases.len(), 2);
        assert!(!aliases[0].named);
        assert!(!aliases[0].extra);
        assert!(aliases[1].named);
        assert!(aliases[1].extra);
    }

    #[test]
    fn test_node_types_distinguish_supertype_dependencies_by_namedness() {
        let mut pool = RulePool::default();
        let document = named(&mut pool, "_super");
        let supertype = {
            let item = named(&mut pool, "item");
            let item = alias(&mut pool, item, "_super", false);
            let other = named(&mut pool, "other");
            pool.choice(&[item, other])
        };
        let item = string(&mut pool, "x");
        let other = string(&mut pool, "y");
        let super_name = pool.intern("_super");
        let node_types = get_node_types(InputGrammar {
            supertype_names: vec![super_name],
            variables: vec![
                Variable {
                    name: pool.intern("document"),
                    root: document,
                },
                Variable {
                    name: super_name,
                    root: supertype,
                },
                Variable {
                    name: pool.intern("item"),
                    root: item,
                },
                Variable {
                    name: pool.intern("other"),
                    root: other,
                },
            ],
            pool,
            ..Default::default()
        })
        .unwrap();

        let mut named = node_types
            .iter()
            .filter(|node_type| node_type.kind == super_name)
            .map(|node_type| node_type.named)
            .collect::<Vec<_>>();
        named.sort_unstable();
        assert_eq!(named, [false, true]);
    }

    #[test]
    fn test_node_types_with_alias_matching_canonical_supertype() {
        let mut pool = RulePool::default();
        let document = {
            let node = named(&mut pool, "_node");
            let node = alias(&mut pool, node, "_super", true);
            let supertype = named(&mut pool, "_super");
            pool.choice(&[node, supertype])
        };
        let supertype = {
            let (one, two) = (named(&mut pool, "one"), named(&mut pool, "two"));
            pool.choice(&[one, two])
        };
        let node = {
            let value = named(&mut pool, "value");
            let suffix = string(&mut pool, "?");
            pool.seq(&[value, suffix])
        };
        let one = string(&mut pool, "1");
        let two = string(&mut pool, "2");
        let value = pattern(&mut pool, "[a-z]+");
        let super_name = pool.intern("_super");
        let grammar = InputGrammar {
            supertype_names: vec![super_name],
            variables: vec![
                Variable {
                    name: pool.intern("document"),
                    root: document,
                },
                Variable {
                    name: super_name,
                    root: supertype,
                },
                Variable {
                    name: pool.intern("_node"),
                    root: node,
                },
                Variable {
                    name: pool.intern("one"),
                    root: one,
                },
                Variable {
                    name: pool.intern("two"),
                    root: two,
                },
                Variable {
                    name: pool.intern("value"),
                    root: value,
                },
            ],
            pool,
            ..Default::default()
        };
        let PreparedGrammar {
            syntax_grammar,
            lexical_grammar,
            inlines,
            default_aliases,
            str_pool,
        } = prepare_grammar(grammar, &mut Vec::new()).unwrap();
        let error = get_variable_info(
            &syntax_grammar,
            &lexical_grammar,
            &default_aliases,
            &inlines,
            &str_pool,
        )
        .unwrap_err();

        assert_eq!(
            error,
            VariableInfoError::SupertypeAliasCollision("_super".into())
        );
    }

    /// A supertype whose only child is a hidden external token must not cause
    /// generation to panic. The subtype map must skip entries with empty subtypes
    /// to avoid a lookup failure in the topological sort.
    #[test]
    fn test_node_types_supertype_with_only_hidden_child() {
        let mut pool = RulePool::default();
        let v1 = {
            let (a, b) = (named(&mut pool, "_type_a"), named(&mut pool, "_type_b"));
            pool.seq(&[a, b])
        };
        let type_a = {
            let (a, b) = (named(&mut pool, "v2"), named(&mut pool, "v3"));
            pool.choice(&[a, b])
        };
        let v2 = string(&mut pool, "x");
        let v3 = string(&mut pool, "y");
        let type_b = external(&mut pool, 0);
        let hidden_ext = named(&mut pool, "_hidden_ext");
        let node_types = get_node_types(InputGrammar {
            supertype_names: vec![pool.intern("_type_a"), pool.intern("_type_b")],
            external_roots: vec![hidden_ext],
            variables: vec![
                Variable {
                    name: pool.intern("v1"),
                    root: v1,
                },
                // Supertype A: a normal choice of named subtypes
                Variable {
                    name: pool.intern("_type_a"),
                    root: type_a,
                },
                Variable {
                    name: pool.intern("v2"),
                    root: v2,
                },
                Variable {
                    name: pool.intern("v3"),
                    root: v3,
                },
                // Supertype B: a hidden external token with no subtypes
                Variable {
                    name: pool.intern("_type_b"),
                    root: type_b,
                },
            ],
            pool,
            ..Default::default()
        });
        assert!(node_types.is_ok());
    }

    #[test]
    fn test_node_types_for_children_without_fields() {
        let mut pool = RulePool::default();
        let v1 = {
            let a = named(&mut pool, "v2");
            let f1 = {
                let v3 = named(&mut pool, "v3");
                field(&mut pool, "f1", v3)
            };
            let c = named(&mut pool, "v4");
            pool.seq(&[a, f1, c])
        };
        let v2 = {
            let open = string(&mut pool, "{");
            let mid = {
                let v3 = named(&mut pool, "v3");
                let blank = pool.blank();
                pool.choice(&[v3, blank])
            };
            let close = string(&mut pool, "}");
            pool.seq(&[open, mid, close])
        };
        let v3 = string(&mut pool, "x");
        let v4 = string(&mut pool, "y");
        let v1_name = pool.intern("v1");
        let v2_name = pool.intern("v2");
        let v3_name = pool.intern("v3");
        let v4_name = pool.intern("v4");
        let f1_name = pool.intern("f1");
        let node_types = get_node_types(InputGrammar {
            variables: vec![
                Variable {
                    name: pool.intern("v1"),
                    root: v1,
                },
                Variable {
                    name: pool.intern("v2"),
                    root: v2,
                },
                Variable {
                    name: pool.intern("v3"),
                    root: v3,
                },
                Variable {
                    name: pool.intern("v4"),
                    root: v4,
                },
            ],
            pool,
            ..Default::default()
        })
        .unwrap();

        assert_eq!(
            node_types[0],
            NodeInfoJSON {
                kind: v1_name,
                named: true,
                root: true,
                extra: false,
                subtypes: None,
                children: Some(FieldInfoJSON {
                    multiple: true,
                    required: true,
                    types: vec![
                        NodeTypeRef {
                            kind: v2_name,
                            named: true,
                        },
                        NodeTypeRef {
                            kind: v4_name,
                            named: true,
                        },
                    ]
                }),
                fields: Some(
                    vec![(
                        f1_name,
                        FieldInfoJSON {
                            multiple: false,
                            required: true,
                            types: vec![NodeTypeRef {
                                kind: v3_name,
                                named: true,
                            }]
                        }
                    ),]
                    .into_iter()
                    .collect()
                )
            }
        );
        assert_eq!(
            node_types[1],
            NodeInfoJSON {
                kind: v2_name,
                named: true,
                root: false,
                extra: false,
                subtypes: None,
                children: Some(FieldInfoJSON {
                    multiple: false,
                    required: false,
                    types: vec![NodeTypeRef {
                        kind: v3_name,
                        named: true,
                    },]
                }),
                fields: Some(NodeFields::default()),
            }
        );
    }

    #[test]
    fn test_node_types_with_inlined_rules() {
        let mut pool = RulePool::default();
        let v1 = {
            let (a, b) = (named(&mut pool, "v2"), named(&mut pool, "v3"));
            pool.seq(&[a, b])
        };
        let v2 = {
            let a = string(&mut pool, "a");
            alias(&mut pool, a, "x", true)
        };
        let v3 = string(&mut pool, "b");
        let v1_name = pool.intern("v1");
        let v3_name = pool.intern("v3");
        let x_name = pool.intern("x");
        let node_types = get_node_types(InputGrammar {
            inline_names: vec![pool.intern("v2")],
            variables: vec![
                Variable {
                    name: pool.intern("v1"),
                    root: v1,
                },
                // v2 should not appear in the node types, since it is inlined
                Variable {
                    name: pool.intern("v2"),
                    root: v2,
                },
                Variable {
                    name: pool.intern("v3"),
                    root: v3,
                },
            ],
            pool,
            ..Default::default()
        })
        .unwrap();

        assert_eq!(
            node_types[0],
            NodeInfoJSON {
                kind: v1_name,
                named: true,
                root: true,
                extra: false,
                subtypes: None,
                children: Some(FieldInfoJSON {
                    multiple: true,
                    required: true,
                    types: vec![
                        NodeTypeRef {
                            kind: v3_name,
                            named: true,
                        },
                        NodeTypeRef {
                            kind: x_name,
                            named: true,
                        },
                    ]
                }),
                fields: Some(NodeFields::default()),
            }
        );
    }

    #[test]
    fn test_node_types_aliased_inline_unit_shape() {
        let mut pool = RulePool::default();
        let source_file_name = pool.intern("source_file");
        let inlined_name = pool.intern("inlined");
        let wrapper_name = pool.intern("_wrapper");
        let value_name = pool.intern("_value");
        let name_name = pool.intern("name");
        let number_name = pool.intern("number");
        let thing_name = pool.intern("thing");
        let inlined_symbol = named(&mut pool, "inlined");
        let source_file = pool.repeat(inlined_symbol);
        let inlined_token = string(&mut pool, "inlined");
        let wrapper_symbol = named(&mut pool, "_wrapper");
        let aliased_wrapper = alias(&mut pool, wrapper_symbol, "thing", true);
        let inlined = pool.seq(&[inlined_token, aliased_wrapper]);
        let wrapper = named(&mut pool, "_value");
        let value_name_symbol = named(&mut pool, "name");
        let number_name_symbol = named(&mut pool, "number");
        let value = pool.choice(&[value_name_symbol, number_name_symbol]);
        let nodes = get_node_types(InputGrammar {
            inline_names: vec![wrapper_name],
            variables: vec![
                Variable {
                    name: source_file_name,
                    root: source_file,
                },
                Variable {
                    name: inlined_name,
                    root: inlined,
                },
                Variable {
                    name: wrapper_name,
                    root: wrapper,
                },
                Variable {
                    name: value_name,
                    root: value,
                },
                Variable {
                    name: name_name,
                    root: pattern(&mut pool, "[a-z]+"),
                },
                Variable {
                    name: number_name,
                    root: pattern(&mut pool, "[0-9]+"),
                },
            ],
            pool,
            ..Default::default()
        })
        .unwrap();

        assert_eq!(
            nodes.iter().find(|node| node.kind == thing_name),
            Some(&NodeInfoJSON {
                kind: thing_name,
                named: true,
                root: false,
                extra: false,
                fields: Some(NodeFields::default()),
                children: Some(FieldInfoJSON {
                    multiple: false,
                    required: true,
                    types: vec![
                        NodeTypeRef {
                            kind: name_name,
                            named: true
                        },
                        NodeTypeRef {
                            kind: number_name,
                            named: true
                        },
                    ],
                }),
                subtypes: None,
            })
        );
    }

    #[test]
    fn test_node_types_inlined_field_overrides_inner_field() {
        let mut pool = RulePool::default();
        let source_file_name = pool.intern("source_file");
        let pair_name = pool.intern("_pair");
        let name_name = pool.intern("name");
        let outer_name = pool.intern("outer");
        let name = named(&mut pool, "name");
        let head = field(&mut pool, "inner", name);
        let pair = pool.seq(&[head, name]);
        let pair_symbol = named(&mut pool, "_pair");
        let source_file = field(&mut pool, "outer", pair_symbol);
        let nodes = get_node_types(InputGrammar {
            inline_names: vec![pair_name],
            variables: vec![
                Variable {
                    name: source_file_name,
                    root: source_file,
                },
                Variable {
                    name: pair_name,
                    root: pair,
                },
                Variable {
                    name: name_name,
                    root: pattern(&mut pool, "[a-z]+"),
                },
            ],
            pool,
            ..Default::default()
        })
        .unwrap();

        assert_eq!(
            nodes.iter().find(|node| node.kind == source_file_name),
            Some(&NodeInfoJSON {
                kind: source_file_name,
                named: true,
                root: true,
                extra: false,
                fields: Some(NodeFields::from([(
                    outer_name,
                    FieldInfoJSON {
                        multiple: true,
                        required: true,
                        types: vec![NodeTypeRef {
                            kind: name_name,
                            named: true,
                        }],
                    },
                )])),
                children: None,
                subtypes: None,
            })
        );
    }

    #[test]
    fn test_node_types_aliased_inline_repetition() {
        for with_head_field in [false, true] {
            let mut pool = RulePool::default();
            let source_file_name = pool.intern("source_file");
            let inline_name = pool.intern("_path");
            let path_name = pool.intern("path");
            let name_name = pool.intern("name");
            let head_name = pool.intern("head");
            let name = named(&mut pool, "name");
            let dot = string(&mut pool, ".");
            let tail = pool.seq(&[dot, name]);
            let tail = pool.repeat(tail);
            let blank = pool.blank();
            let tail = pool.choice(&[tail, blank]);
            let head = named(&mut pool, "name");
            let head = if with_head_field {
                field(&mut pool, "head", head)
            } else {
                head
            };
            let path = pool.seq(&[head, tail]);
            let path_symbol = named(&mut pool, "_path");
            let source_file = alias(&mut pool, path_symbol, "path", true);
            let nodes = get_node_types(InputGrammar {
                inline_names: vec![inline_name],
                variables: vec![
                    Variable {
                        name: source_file_name,
                        root: source_file,
                    },
                    Variable {
                        name: inline_name,
                        root: path,
                    },
                    Variable {
                        name: name_name,
                        root: pattern(&mut pool, "[a-z]+"),
                    },
                ],
                pool,
                ..Default::default()
            })
            .unwrap();

            assert_eq!(
                nodes.iter().find(|node| node.kind == source_file_name),
                Some(&NodeInfoJSON {
                    kind: source_file_name,
                    named: true,
                    root: true,
                    extra: false,
                    fields: Some(if with_head_field {
                        NodeFields::from([(
                            head_name,
                            FieldInfoJSON {
                                multiple: false,
                                required: true,
                                types: vec![NodeTypeRef {
                                    kind: path_name,
                                    named: true,
                                }],
                            },
                        )])
                    } else {
                        NodeFields::default()
                    }),
                    children: Some(FieldInfoJSON {
                        multiple: !with_head_field,
                        required: !with_head_field,
                        types: vec![NodeTypeRef {
                            kind: path_name,
                            named: true,
                        }],
                    }),
                    subtypes: None,
                }),
                "with_head_field={with_head_field}",
            );
            assert_eq!(
                nodes.iter().find(|node| node.kind == path_name),
                Some(&NodeInfoJSON {
                    kind: path_name,
                    named: true,
                    root: false,
                    extra: false,
                    fields: Some(NodeFields::default()),
                    children: Some(FieldInfoJSON {
                        multiple: true,
                        required: false,
                        types: vec![NodeTypeRef {
                            kind: name_name,
                            named: true,
                        }],
                    }),
                    subtypes: None,
                }),
                "with_head_field={with_head_field}",
            );
        }
    }

    #[test]
    fn test_node_types_for_aliased_nodes() {
        let mut pool = RulePool::default();
        let thing = {
            let (a, b) = (named(&mut pool, "type"), named(&mut pool, "expression"));
            pool.choice(&[a, b])
        };
        let ty = {
            let id = {
                let inner = named(&mut pool, "identifier");
                alias(&mut pool, inner, "type_identifier", true)
            };
            let void = string(&mut pool, "void");
            pool.choice(&[id, void])
        };
        let expression = {
            let id = named(&mut pool, "identifier");
            let foo = {
                let inner = named(&mut pool, "foo_identifier");
                alias(&mut pool, inner, "identifier", true)
            };
            pool.choice(&[id, foo])
        };
        let identifier = pattern(&mut pool, "\\w+");
        let foo_identifier = pattern(&mut pool, "[\\w-]+");
        let identifier_name = pool.intern("identifier");
        let foo_identifier_name = pool.intern("foo_identifier");
        let type_identifier_name = pool.intern("type_identifier");
        let node_types = get_node_types(InputGrammar {
            variables: vec![
                Variable {
                    name: pool.intern("thing"),
                    root: thing,
                },
                Variable {
                    name: pool.intern("type"),
                    root: ty,
                },
                Variable {
                    name: pool.intern("expression"),
                    root: expression,
                },
                Variable {
                    name: pool.intern("identifier"),
                    root: identifier,
                },
                Variable {
                    name: pool.intern("foo_identifier"),
                    root: foo_identifier,
                },
            ],
            pool,
            ..Default::default()
        })
        .unwrap();

        assert_eq!(
            node_types.iter().find(|t| t.kind == foo_identifier_name),
            None
        );
        assert_eq!(
            node_types.iter().find(|t| t.kind == identifier_name),
            Some(&NodeInfoJSON {
                kind: identifier_name,
                named: true,
                root: false,
                extra: false,
                subtypes: None,
                children: None,
                fields: None,
            })
        );
        assert_eq!(
            node_types.iter().find(|t| t.kind == type_identifier_name),
            Some(&NodeInfoJSON {
                kind: type_identifier_name,
                named: true,
                root: false,
                extra: false,
                subtypes: None,
                children: None,
                fields: None,
            })
        );
    }

    #[test]
    fn test_node_types_with_multiple_valued_fields() {
        let mut pool = RulePool::default();
        let a = {
            let first = {
                let blank = pool.blank();
                let rep = {
                    let f1 = {
                        let b = named(&mut pool, "b");
                        field(&mut pool, "f1", b)
                    };
                    pool.repeat(f1)
                };
                pool.choice(&[blank, rep])
            };
            let second = {
                let c = named(&mut pool, "c");
                pool.repeat(c)
            };
            pool.seq(&[first, second])
        };
        let b = string(&mut pool, "b");
        let c = string(&mut pool, "c");
        let a_name = pool.intern("a");
        let b_name = pool.intern("b");
        let c_name = pool.intern("c");
        let f1_name = pool.intern("f1");
        let node_types = get_node_types(InputGrammar {
            variables: vec![
                Variable {
                    name: pool.intern("a"),
                    root: a,
                },
                Variable {
                    name: pool.intern("b"),
                    root: b,
                },
                Variable {
                    name: pool.intern("c"),
                    root: c,
                },
            ],
            pool,
            ..Default::default()
        })
        .unwrap();

        assert_eq!(
            node_types[0],
            NodeInfoJSON {
                kind: a_name,
                named: true,
                root: true,
                extra: false,
                subtypes: None,
                children: Some(FieldInfoJSON {
                    multiple: true,
                    required: true,
                    types: vec![NodeTypeRef {
                        kind: c_name,
                        named: true,
                    },]
                }),
                fields: Some(
                    vec![(
                        f1_name,
                        FieldInfoJSON {
                            multiple: true,
                            required: false,
                            types: vec![NodeTypeRef {
                                kind: b_name,
                                named: true,
                            }]
                        }
                    )]
                    .into_iter()
                    .collect()
                ),
            }
        );
    }

    #[test]
    fn test_node_types_with_fields_on_hidden_tokens() {
        let mut pool = RulePool::default();
        let script = {
            let a = {
                let pat = pattern(&mut pool, "hi");
                field(&mut pool, "a", pat)
            };
            let b = {
                let pat = pattern(&mut pool, "bye");
                field(&mut pool, "b", pat)
            };
            pool.seq(&[a, b])
        };
        let script_name = pool.intern("script");
        let node_types = get_node_types(InputGrammar {
            variables: vec![Variable {
                name: pool.intern("script"),
                root: script,
            }],
            pool,
            ..Default::default()
        })
        .unwrap();

        assert_eq!(
            node_types,
            [NodeInfoJSON {
                kind: script_name,
                named: true,
                root: true,
                extra: false,
                fields: Some(NodeFields::default()),
                children: None,
                subtypes: None
            }]
        );
    }

    #[test]
    fn test_node_types_with_multiple_rules_same_alias_name() {
        let mut pool = RulePool::default();
        let script = {
            let a = named(&mut pool, "a");
            let b = {
                let inner = named(&mut pool, "b");
                alias(&mut pool, inner, "a", true)
            };
            pool.choice(&[a, b])
        };
        let a = {
            let f1 = {
                let s = string(&mut pool, "1");
                field(&mut pool, "f1", s)
            };
            let f2 = {
                let s = string(&mut pool, "2");
                field(&mut pool, "f2", s)
            };
            pool.seq(&[f1, f2])
        };
        let b = {
            let f2a = {
                let s = string(&mut pool, "22");
                field(&mut pool, "f2", s)
            };
            let f2b = {
                let s = string(&mut pool, "222");
                field(&mut pool, "f2", s)
            };
            let f3 = {
                let s = string(&mut pool, "3");
                field(&mut pool, "f3", s)
            };
            pool.seq(&[f2a, f2b, f3])
        };
        let a_name = pool.intern("a");
        let script_name = pool.intern("script");
        let name_1 = pool.intern("1");
        let name_2 = pool.intern("2");
        let name_22 = pool.intern("22");
        let name_222 = pool.intern("222");
        let name_3 = pool.intern("3");
        let f1_name = pool.intern("f1");
        let f2_name = pool.intern("f2");
        let f3_name = pool.intern("f3");
        let node_types = get_node_types(InputGrammar {
            variables: vec![
                Variable {
                    name: pool.intern("script"),
                    root: script,
                },
                Variable {
                    name: pool.intern("a"),
                    root: a,
                },
                Variable {
                    name: pool.intern("b"),
                    root: b,
                },
            ],
            pool,
            ..Default::default()
        })
        .unwrap();

        assert_eq!(
            &node_types.iter().map(|t| t.kind).collect::<Vec<_>>(),
            &[
                a_name,
                script_name,
                name_1,
                name_2,
                name_22,
                name_222,
                name_3
            ],
        );

        assert_eq!(
            &node_types[0..2],
            &[
                // A combination of the types for `a` and `b`.
                NodeInfoJSON {
                    kind: a_name,
                    named: true,
                    root: false,
                    extra: false,
                    subtypes: None,
                    children: None,
                    fields: Some(
                        vec![
                            (
                                f1_name,
                                FieldInfoJSON {
                                    multiple: false,
                                    required: false,
                                    types: vec![NodeTypeRef {
                                        kind: name_1,
                                        named: false,
                                    }]
                                }
                            ),
                            (
                                f2_name,
                                FieldInfoJSON {
                                    multiple: true,
                                    required: true,
                                    types: vec![
                                        NodeTypeRef {
                                            kind: name_2,
                                            named: false,
                                        },
                                        NodeTypeRef {
                                            kind: name_22,
                                            named: false,
                                        },
                                        NodeTypeRef {
                                            kind: name_222,
                                            named: false,
                                        }
                                    ]
                                },
                            ),
                            (
                                f3_name,
                                FieldInfoJSON {
                                    multiple: false,
                                    required: false,
                                    types: vec![NodeTypeRef {
                                        kind: name_3,
                                        named: false,
                                    }]
                                }
                            ),
                        ]
                        .into_iter()
                        .collect()
                    ),
                },
                NodeInfoJSON {
                    kind: script_name,
                    named: true,
                    root: true,
                    extra: false,
                    subtypes: None,
                    // Only one node
                    children: Some(FieldInfoJSON {
                        multiple: false,
                        required: true,
                        types: vec![NodeTypeRef {
                            kind: a_name,
                            named: true,
                        }]
                    }),
                    fields: Some(NodeFields::default()),
                }
            ]
        );
    }

    #[test]
    fn test_node_types_with_tokens_aliased_to_match_rules() {
        let mut pool = RulePool::default();
        let a = {
            let (b, c) = (named(&mut pool, "b"), named(&mut pool, "c"));
            pool.seq(&[b, c])
        };
        let b = {
            let (c1, mid, c2) = (
                named(&mut pool, "c"),
                string(&mut pool, "B"),
                named(&mut pool, "c"),
            );
            pool.seq(&[c1, mid, c2])
        };
        let c = {
            let cc = string(&mut pool, "C");
            let d = {
                // This token is aliased as a `b`, which will produce a `b` node
                // with no children.
                let inner = string(&mut pool, "D");
                alias(&mut pool, inner, "b", true)
            };
            pool.choice(&[cc, d])
        };

        let name_a = pool.intern("a");
        let name_b = pool.intern("b");
        let name_c = pool.intern("c");
        let name_capital_b = pool.intern("B");
        let name_capital_c = pool.intern("C");
        // above Alias D
        let node_types = get_node_types(InputGrammar {
            variables: vec![
                Variable {
                    name: pool.intern("a"),
                    root: a,
                },
                // Ordinarily, `b` nodes have two named `c` children.
                Variable {
                    name: pool.intern("b"),
                    root: b,
                },
                Variable {
                    name: pool.intern("c"),
                    root: c,
                },
            ],
            pool,
            ..Default::default()
        })
        .unwrap();

        assert_eq!(
            node_types.iter().map(|n| n.kind).collect::<Vec<_>>(),
            &[name_a, name_b, name_c, name_capital_b, name_capital_c]
        );
        assert_eq!(
            node_types[1],
            NodeInfoJSON {
                kind: name_b,
                named: true,
                root: false,
                extra: false,
                subtypes: None,
                children: Some(FieldInfoJSON {
                    multiple: true,
                    required: false,
                    types: vec![NodeTypeRef {
                        kind: name_c,
                        named: true,
                    }]
                }),
                fields: Some(NodeFields::default()),
            }
        );
    }

    #[test]
    fn test_get_variable_info() {
        let mut interner = StrPool::default();
        let field1 = interner.intern("field1");
        let field2 = interner.intern("field2");
        let lexical_grammar = build_lexical_grammar(&mut interner);
        let grammar = build_syntax_grammar(
            &mut interner,
            vec![
                // Required field `field1` has only one node type.
                (
                    "rule0",
                    VariableType::Named,
                    vec![vec![
                        step(Symbol::terminal(0), None),
                        step(Symbol::non_terminal(1), Some(field1)),
                    ]],
                ),
                // Hidden node
                (
                    "_rule1",
                    VariableType::Hidden,
                    vec![vec![step(Symbol::terminal(1), None)]],
                ),
                // Optional field `field2` can have two possible node types.
                (
                    "rule2",
                    VariableType::Named,
                    vec![
                        vec![step(Symbol::terminal(0), None)],
                        vec![
                            step(Symbol::terminal(0), None),
                            step(Symbol::terminal(2), Some(field2)),
                        ],
                        vec![
                            step(Symbol::terminal(0), None),
                            step(Symbol::terminal(3), Some(field2)),
                        ],
                    ],
                ),
            ],
            vec![],
        );
        let variable_info = get_variable_info(
            &grammar,
            &lexical_grammar,
            &AliasMap::default(),
            &InlinedProductionMap::default(),
            &interner,
        )
        .unwrap();

        assert_eq!(
            variable_info[0].fields,
            vec![(
                field1,
                FieldInfo {
                    quantity: ChildQuantity {
                        exists: true,
                        required: true,
                        multiple: false
                    },
                    types: vec![ChildType::Normal(Symbol::terminal(1))]
                }
            )]
            .into_iter()
            .collect()
        );
        assert_eq!(
            variable_info[2].fields,
            vec![(
                field2,
                FieldInfo {
                    quantity: ChildQuantity {
                        exists: true,
                        required: false,
                        multiple: false
                    },
                    types: vec![
                        ChildType::Normal(Symbol::terminal(2)),
                        ChildType::Normal(Symbol::terminal(3))
                    ]
                }
            )]
            .into_iter()
            .collect()
        );
    }

    #[test]
    fn test_get_variable_info_with_repetitions_inside_fields() {
        let mut interner = StrPool::default();
        let field1 = interner.intern("field1");
        let lexical_grammar = build_lexical_grammar(&mut interner);
        let grammar = build_syntax_grammar(
            &mut interner,
            vec![
                // Field associated with a repetiation.
                (
                    "rule0",
                    VariableType::Named,
                    vec![vec![step(Symbol::non_terminal(1), Some(field1))], vec![]],
                ),
                (
                    "_rule0_repeat",
                    VariableType::Hidden,
                    vec![
                        vec![step(Symbol::terminal(1), None)],
                        vec![
                            step(Symbol::non_terminal(1), None),
                            step(Symbol::non_terminal(1), None),
                        ],
                    ],
                ),
            ],
            vec![],
        );
        let variable_info = get_variable_info(
            &grammar,
            &lexical_grammar,
            &AliasMap::default(),
            &InlinedProductionMap::default(),
            &interner,
        )
        .unwrap();

        assert_eq!(
            variable_info[0].fields,
            vec![(
                field1,
                FieldInfo {
                    quantity: ChildQuantity {
                        exists: true,
                        required: false,
                        multiple: true
                    },
                    types: vec![ChildType::Normal(Symbol::terminal(1))],
                }
            )]
            .into_iter()
            .collect()
        );
    }

    #[test]
    fn test_get_variable_info_with_inherited_fields() {
        let mut interner = StrPool::default();
        let field1 = interner.intern("field1");
        let dot = interner.intern(".");
        let lexical_grammar = build_lexical_grammar(&mut interner);
        let grammar = build_syntax_grammar(
            &mut interner,
            vec![
                (
                    "rule0",
                    VariableType::Named,
                    vec![
                        vec![
                            step(Symbol::terminal(0), None),
                            step(Symbol::non_terminal(1), None),
                            step(Symbol::terminal(1), None),
                        ],
                        vec![step(Symbol::non_terminal(1), None)],
                    ],
                ),
                // Hidden node with fields
                (
                    "_rule1",
                    VariableType::Hidden,
                    vec![vec![
                        ProductionStep::pack(
                            Symbol::terminal(2),
                            Precedence::None,
                            None,
                            Some(Alias {
                                value: dot,
                                is_named: false,
                            }),
                            None,
                            ProductionStep::NO_RESERVED_WORDS,
                        ),
                        step(Symbol::terminal(3), Some(field1)),
                    ]],
                ),
            ],
            vec![],
        );
        let variable_info = get_variable_info(
            &grammar,
            &lexical_grammar,
            &AliasMap::default(),
            &InlinedProductionMap::default(),
            &interner,
        )
        .unwrap();

        assert_eq!(
            variable_info[0].fields,
            vec![(
                field1,
                FieldInfo {
                    quantity: ChildQuantity {
                        exists: true,
                        required: true,
                        multiple: false
                    },
                    types: vec![ChildType::Normal(Symbol::terminal(3))]
                }
            )]
            .into_iter()
            .collect()
        );
        assert_eq!(
            variable_info[0].children_without_fields,
            FieldInfo {
                quantity: ChildQuantity {
                    exists: true,
                    required: false,
                    multiple: true
                },
                types: vec![
                    ChildType::Normal(Symbol::terminal(0)),
                    ChildType::Normal(Symbol::terminal(1))
                ]
            }
        );
    }

    #[test]
    fn test_get_variable_info_with_supertypes() {
        let mut interner = StrPool::default();
        let field1 = interner.intern("field1");
        let lexical_grammar = build_lexical_grammar(&mut interner);
        let grammar = build_syntax_grammar(
            &mut interner,
            vec![
                (
                    "rule0",
                    VariableType::Named,
                    vec![vec![
                        step(Symbol::terminal(0), None),
                        step(Symbol::non_terminal(1), Some(field1)),
                        step(Symbol::terminal(1), None),
                    ]],
                ),
                (
                    "_rule1",
                    VariableType::Hidden,
                    vec![
                        vec![step(Symbol::terminal(2), None)],
                        vec![step(Symbol::terminal(3), None)],
                    ],
                ),
            ],
            // _rule1 is a supertype
            vec![Symbol::non_terminal(1)],
        );
        let variable_info = get_variable_info(
            &grammar,
            &lexical_grammar,
            &AliasMap::default(),
            &InlinedProductionMap::default(),
            &interner,
        )
        .unwrap();

        assert_eq!(
            variable_info[0].fields,
            vec![(
                field1,
                FieldInfo {
                    quantity: ChildQuantity {
                        exists: true,
                        required: true,
                        multiple: false
                    },
                    types: vec![ChildType::Normal(Symbol::non_terminal(1))]
                }
            )]
            .into_iter()
            .collect()
        );
    }

    #[test]
    fn test_get_variable_info_with_fields_inside_supertypes() {
        let mut interner = StrPool::default();
        let field = interner.intern("value");
        let lexical_grammar = build_lexical_grammar(&mut interner);
        for parent_field in [None, Some(field)] {
            let grammar = build_syntax_grammar(
                &mut interner,
                vec![
                    (
                        "parent",
                        VariableType::Named,
                        vec![vec![step(Symbol::non_terminal(1), None)]],
                    ),
                    (
                        "_hidden",
                        VariableType::Hidden,
                        vec![vec![step(Symbol::non_terminal(2), parent_field)]],
                    ),
                    (
                        "_supertype",
                        VariableType::Hidden,
                        vec![vec![step(Symbol::terminal(0), Some(field))]],
                    ),
                ],
                vec![Symbol::non_terminal(2)],
            );
            let info = get_variable_info(
                &grammar,
                &lexical_grammar,
                &AliasMap::default(),
                &InlinedProductionMap::default(),
                &interner,
            )
            .unwrap();
            // Fields cross the supertype and hidden rule, while the supertype
            // remains an abstract child type. Assigning the same field on the
            // supertype step must not count the child twice.
            assert_eq!(info[0].fields[&field].quantity, ChildQuantity::one());
            assert_eq!(
                info[0].fields[&field].types,
                vec![ChildType::Normal(if parent_field.is_some() {
                    Symbol::non_terminal(2)
                } else {
                    Symbol::terminal(0)
                })]
            );
            assert!(
                info[0]
                    .children
                    .types
                    .contains(&ChildType::Normal(Symbol::non_terminal(2)))
            );
            assert!(
                !info[0]
                    .children
                    .types
                    .contains(&ChildType::Normal(Symbol::terminal(0)))
            );
        }
    }

    #[test]
    fn test_get_variable_info_with_aliased_supertype_fields() {
        let mut interner = StrPool::default();
        let field = interner.intern("inner");
        let lexical_grammar = build_lexical_grammar(&mut interner);
        let mut child = step(Symbol::non_terminal(1), None);
        child.set_alias(Some(Alias {
            value: interner.intern("wrapper"),
            is_named: true,
        }));
        let grammar = build_syntax_grammar(
            &mut interner,
            vec![
                ("parent", VariableType::Named, vec![vec![child]]),
                (
                    "_supertype",
                    VariableType::Hidden,
                    vec![vec![step(Symbol::terminal(0), Some(field))]],
                ),
            ],
            vec![Symbol::non_terminal(1)],
        );
        let info = get_variable_info(
            &grammar,
            &lexical_grammar,
            &AliasMap::default(),
            &InlinedProductionMap::default(),
            &interner,
        )
        .unwrap();
        assert!(info[1].fields.contains_key(&field));
        assert!(info[0].fields.is_empty());
    }

    #[test]
    fn test_supertype_and_inline_conflict() {
        // v1: field("f1", _v2)
        // _v2: choice(v3, v4)
        // supertypes: [_v2]
        // inline: [_v2]
        let mut pool = RulePool::default();
        let v1_name = pool.intern("v1");
        let v2_name = pool.intern("_v2");
        let v3_name = pool.intern("v3");
        let v4_name = pool.intern("v4");
        let f1_name = pool.intern("f1");
        let v1_root = {
            let v2 = pool.named_symbol(v2_name);
            field(&mut pool, "f1", v2)
        };
        let v2_root = {
            let v3 = named(&mut pool, "v3");
            let v4 = named(&mut pool, "v4");
            pool.choice(&[v3, v4])
        };
        let v3_root = string(&mut pool, "x");
        let v4_root = string(&mut pool, "y");
        let grammar = InputGrammar {
            variables: vec![
                Variable {
                    name: v1_name,
                    root: v1_root,
                },
                Variable {
                    name: v2_name,
                    root: v2_root,
                },
                Variable {
                    name: v3_name,
                    root: v3_root,
                },
                Variable {
                    name: v4_name,
                    root: v4_root,
                },
            ],
            supertype_names: vec![v2_name],
            inline_names: vec![v2_name],
            pool,
            ..Default::default()
        };

        let node_types = get_node_types(grammar).unwrap();

        // The supertype entry for `_v2` is dropped, since the rule is inlined
        // away and can never appear in a tree. Previously a phantom `_v2`
        // entry with subtypes was emitted.
        assert!(node_types.iter().all(|n| n.kind != v2_name));
        let v1 = node_types.iter().find(|n| n.kind == v1_name).unwrap();
        assert_eq!(
            v1.fields.as_ref().unwrap()[&f1_name].types,
            vec![
                NodeTypeRef {
                    kind: v3_name,
                    named: true,
                },
                NodeTypeRef {
                    kind: v4_name,
                    named: true,
                },
            ]
        );
    }

    fn get_node_types(grammar: InputGrammar) -> SuperTypeCycleResult<Vec<NodeInfoJSON>> {
        let PreparedGrammar {
            syntax_grammar,
            lexical_grammar,
            inlines,
            default_aliases,
            str_pool,
        } = prepare_grammar(grammar, &mut Vec::new()).unwrap();
        let variable_info = get_variable_info(
            &syntax_grammar,
            &lexical_grammar,
            &default_aliases,
            &inlines,
            &str_pool,
        )
        .unwrap();
        generate_node_types(
            &syntax_grammar,
            &lexical_grammar,
            &default_aliases,
            &variable_info,
            &inlines,
            &str_pool,
        )
    }

    fn named(p: &mut RulePool, name: &str) -> RuleId {
        let name = p.intern(name);
        p.named_symbol(name)
    }
    fn string(p: &mut RulePool, value: &str) -> RuleId {
        let value = p.intern(value);
        p.string(value)
    }
    fn pattern(p: &mut RulePool, value: &str) -> RuleId {
        let (value, flags) = (p.intern(value), p.intern(""));
        p.pattern(value, flags)
    }
    fn field(p: &mut RulePool, name: &str, content: RuleId) -> RuleId {
        let name = p.intern(name);
        p.field(name, content)
    }
    fn alias(p: &mut RulePool, content: RuleId, value: &str, is_named: bool) -> RuleId {
        let value = p.intern(value);
        p.alias(content, value, is_named)
    }
    fn external(p: &mut RulePool, index: u32) -> RuleId {
        p.push_node(Rule::from(Symbol::external(index as usize)))
    }

    fn build_syntax_grammar(
        interner: &mut StrPool,
        variables: Vec<(&str, VariableType, Vec<Vec<ProductionStep>>)>,
        supertype_symbols: Vec<Symbol>,
    ) -> SyntaxGrammar {
        let (mut steps, mut productions, mut var_prods, mut vars) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for (name, kind, prods) in variables {
            let prod_start = productions.len() as u32;
            for prod_steps in prods {
                let steps_start = steps.len() as u32;
                steps.extend(prod_steps);
                productions.push(Production {
                    steps_start,
                    steps_len: steps.len() as u32 - steps_start,
                    dynamic_precedence: 0,
                    requires_eof_lookahead: false,
                });
            }
            var_prods.push((prod_start, productions.len() as u32));
            vars.push(SyntaxVariable {
                name: interner.intern(name),
                kind,
            });
        }
        SyntaxGrammar {
            variables: vars,
            supertype_symbols,
            steps,
            productions,
            var_prods,
            ..Default::default()
        }
    }

    fn build_lexical_grammar(interner: &mut StrPool) -> LexicalGrammar {
        let mut lexical_grammar = LexicalGrammar::default();
        for i in 0..10 {
            lexical_grammar.variables.push(LexicalVariable {
                name: interner.intern(&format!("token_{i}")),
                kind: VariableType::Named,
                implicit_precedence: 0,
                start_state: NfaStateId::default(),
            });
        }
        lexical_grammar
    }

    const fn step(symbol: Symbol, field: Option<StrId>) -> ProductionStep {
        ProductionStep::pack(
            symbol,
            Precedence::None,
            None,
            None,
            field,
            ProductionStep::NO_RESERVED_WORDS,
        )
    }
}
