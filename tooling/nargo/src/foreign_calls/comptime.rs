use acvm::{
    FieldElement,
    acir::brillig::{ForeignCallParam, ForeignCallResult},
    pwg::ForeignCallWaitInfo,
};
use noirc_frontend::hir::comptime::ComptimeOracleExecutor;

use super::ForeignCallExecutor;

/// Lets the comptime interpreter resolve oracle calls through a [`ForeignCallExecutor`], so
/// interpreted code reaches the same mocks and oracle resolver as compiled code.
pub struct ComptimeForeignCallExecutor<E> {
    executor: E,
}

impl<E> ComptimeForeignCallExecutor<E> {
    pub fn new(executor: E) -> Self {
        Self { executor }
    }
}

impl<E: ForeignCallExecutor<FieldElement>> ComptimeOracleExecutor
    for ComptimeForeignCallExecutor<E>
{
    fn execute(
        &mut self,
        name: &str,
        inputs: Vec<ForeignCallParam<FieldElement>>,
    ) -> Result<Vec<ForeignCallParam<FieldElement>>, String> {
        let foreign_call = ForeignCallWaitInfo { function: name.to_string(), inputs };
        let ForeignCallResult { values } =
            self.executor.execute(&foreign_call).map_err(|error| error.to_string())?;
        Ok(values)
    }
}
