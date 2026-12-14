use std::cell::RefCell;
use std::io::Write;
use std::rc::Rc;

use acvm::FieldElement;
use acvm::acir::brillig::ForeignCallParam;

use super::EvaluationTracker;

/// What running comptime code may write to, besides the program being elaborated.
///
/// It is handed to each operation that runs comptime code, so the caller decides per operation
/// where the output goes and whether evaluations are tracked.
#[derive(Default)]
pub struct ComptimeIo {
    /// Receives whatever comptime code prints. `None` discards it.
    pub output: Option<Rc<RefCell<dyn Write>>>,

    /// Records the locations of the comptime expressions which are evaluated, to facilitate code
    /// coverage. `None` records nothing.
    pub evaluation_tracker: Option<EvaluationTracker>,

    /// Resolves calls to oracles the interpreter does not handle itself (anything but `print`
    /// and the `__debug` oracles). `None` makes such a call an `Unimplemented` error.
    pub oracle_executor: Option<Box<dyn ComptimeOracleExecutor>>,
}

/// Resolves oracle calls made by interpreted code.
///
/// Arguments and results use the same layout as an oracle call made from Brillig, so an executor
/// built for executing compiled programs (mocks, an RPC oracle resolver) can serve both: a
/// scalar is a `Single` param, an array or string a single `Array` param holding its flattened
/// elements, a vector a `Single` length followed by an `Array` of its flattened elements, and a
/// struct or tuple the params of each of its fields in turn.
pub trait ComptimeOracleExecutor {
    /// Runs the oracle `name` on `inputs`, returning its outputs or a description of why the
    /// call failed.
    fn execute(
        &mut self,
        name: &str,
        inputs: Vec<ForeignCallParam<FieldElement>>,
    ) -> Result<Vec<ForeignCallParam<FieldElement>>, String>;
}

impl ComptimeIo {
    /// Prints to stdout and tracks nothing.
    pub fn stdout() -> Self {
        Self::printing_to(Rc::new(RefCell::new(std::io::stdout())))
    }

    /// Discards prints and tracks nothing.
    pub fn silent() -> Self {
        Self::default()
    }

    /// Prints to `output` and tracks nothing.
    pub fn printing_to(output: Rc<RefCell<dyn Write>>) -> Self {
        Self { output: Some(output), evaluation_tracker: None, oracle_executor: None }
    }
}
