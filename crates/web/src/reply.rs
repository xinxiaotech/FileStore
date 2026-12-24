//! 接口回答的共同部分：做成了的，和没有做成的原因对应哪个状态码。

use filestore_core::data::DataError;
use filestore_core::keys::KeyError;
use filestore_core::locations::ControlError;
use filestore_core::naming::FsError;
use filestore_core::naming::path::PathError;
use filestore_core::storage::StorageError;

use crate::http::Response;

pub(crate) type R = Result<Response, (u16, String)>;

pub(crate) fn bad(msg: impl ToString) -> (u16, String) {
    (400, msg.to_string())
}

/// 没有做成的原因属于哪一种，决定回答哪个状态码：1. 给的东西不对 400，没有它 404；2. 现在的状态不允许
/// 409；3. 读写不了存储位置 503，没有空间 507；4. 别的（元数据库出错、内容坏了）500。
pub(crate) trait Status: ToString {
    fn status(&self) -> u16;
}

impl Status for DataError {
    fn status(&self) -> u16 {
        match self {
            Self::Invalid(_) => 400,
            Self::BlobNotFound => 404,
            Self::NotNow(_) => 409,
            Self::BufferFull
            | Self::MinCopiesNotMet { no_space: true, .. }
            | Self::Storage(StorageError::NoSpace) => 507,
            Self::ObjectUnavailable(_)
            | Self::Storage(_)
            | Self::NoLocation
            | Self::MinCopiesNotMet { .. }
            | Self::Quarantined(_) => 503,
            Self::Corrupt(_) | Self::Undecodable(..) | Self::RegistrationLost | Self::Meta(_) => {
                500
            }
        }
    }
}

impl Status for FsError {
    fn status(&self) -> u16 {
        match self {
            Self::Rejected(_) | Self::Invalid | Self::NameTooLong | Self::NotDir | Self::IsDir => {
                400
            }
            Self::Access | Self::Perm => 403,
            Self::NoSuch(_) | Self::NotFound | Self::NoAttr => 404,
            Self::Exists | Self::NotEmpty => 409,
            Self::Data(e) => e.status(),
            Self::Meta(_) => 500,
        }
    }
}

impl Status for PathError {
    fn status(&self) -> u16 {
        self.why.status()
    }
}

impl Status for ControlError {
    fn status(&self) -> u16 {
        match self {
            Self::Invalid(_) => 400,
            Self::NoSuch(_) => 404,
            Self::StillNamed(_) | Self::NotNow(_) => 409,
            Self::Data(e) => e.status(),
        }
    }
}

impl Status for KeyError {
    fn status(&self) -> u16 {
        match self {
            Self::NoMaster(_) | Self::Other(_) => 409,
            Self::Control(e) => e.status(),
            Self::Damaged(_) => 500,
        }
    }
}

pub(crate) fn fs_err(e: impl Status) -> (u16, String) {
    (e.status(), e.to_string())
}

pub(crate) fn ok() -> Response {
    Response::json(200, "{\"ok\":true}".into())
}

/// 数不出来时的错误。
pub(crate) fn uncounted() -> (u16, String) {
    (
        500,
        "数不出存储位置上有多少副本：元数据库读不出来，或者服务正在停止".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 状态码看种类，不看说明里的字：元数据库出错不是用户写错了，也不是没有这个东西。
    #[test]
    fn the_status_code_follows_the_kind_of_error() {
        let meta = || DataError::Meta("no such table：不存在".into());
        assert_eq!(meta().status(), 500);
        assert_eq!(FsError::Data(meta()).status(), 500);
        assert_eq!(KeyError::from(meta()).status(), 500);
        assert_eq!(ControlError::from(meta()).status(), 500);
        let path = PathError {
            path: "/已存在".into(),
            why: FsError::NotFound,
        };
        assert_eq!(fs_err(path), (404, "/已存在：不存在".into()));
        assert_eq!(FsError::Data(DataError::BufferFull).status(), 507);
        let storage = |e| DataError::Storage(e).status();
        assert_eq!(storage(StorageError::NoSpace), 507);
        assert_eq!(storage(StorageError::Unavailable), 503);
    }
}
