//! What the node has and its children must not inherit: a place among the last that Linux ends when
//! memory runs out, and many open files.

/// Gives this process the usual place in that order, which a child of the node does not inherit: the
/// node is kept as long as possible, and a call is not. There is no node yet that would pass on its
/// place, so this has nothing to do.
pub fn reset_score() {}

/// Lets this process have as many files open as a node with many peers needs: 65536, or as many as
/// the system allows. It raises nothing yet.
pub fn raise_open_files() {}

/// Gives this process the usual limit of 1024 open files again. Older programs close every number
/// up to the limit when they start, or break above 1024. Nothing was raised yet.
pub fn reset_open_files() {}
