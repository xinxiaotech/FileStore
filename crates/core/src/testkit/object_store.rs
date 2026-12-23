//! 存储层的随机测试：参照模型是一个 `HashMap<id, 字节>`（见 `storage::contract`）。
//!
//! 随机生成 `Put`、`Get`、`Delete` 序列，同时作用于真实的驱动实例和参照模型，
//! 比较每一步的结果。任何驱动实例都应当通过它，新驱动直接调用
//! [`run_actions`] 即可。

use proptest::prelude::*;

use crate::storage::contract::ID_SPACE;
pub use crate::storage::contract::{Action, run_actions};

pub fn action_strategy() -> impl Strategy<Value = Action> {
    let id = 0..ID_SPACE;
    prop_oneof![
        3 => (id.clone(), prop::collection::vec(any::<u8>(), 0..32)).prop_map(|(i, d)| Action::Put(i, d)),
        3 => id.clone().prop_map(Action::Get),
        2 => id.prop_map(Action::Delete),
    ]
}

pub fn actions_strategy() -> impl Strategy<Value = Vec<Action>> {
    prop::collection::vec(action_strategy(), 0..60)
}
