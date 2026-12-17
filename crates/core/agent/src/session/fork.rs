/// Closed semantic meaning of one requested new-branch transition.
///
/// All variants require a typed runtime context-state transition before a
/// backend may publish them. The enum is nevertheless part of the exact
/// operation identity now, so a future supported transition cannot be confused
/// with an acknowledgement-lost request made under another mode.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BranchTransitionMode {
    /// Preserve the exact source semantics while rotating branch context.
    #[default]
    OrdinaryFork,
    /// Recompile and admit an exact new binding and plan on a new branch.
    Rebind,
}
