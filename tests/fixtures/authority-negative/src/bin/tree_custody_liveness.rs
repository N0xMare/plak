use plakd_core::orchestration::tree::{CustodyHost, CustodyLiveness};

struct FabricatedLiveness;
impl CustodyLiveness for FabricatedLiveness {
    fn holder_gone(&self, _: &CustodyHost) -> bool {
        true
    }
}

fn main() {}
