//! Either of the two servers DriveCraft can sync with, behind one type.

use crate::auth::TokenSource;
use crate::graph::GraphClient;
use crate::remote::*;
use crate::sharecraft::ShareCraftRemote;
use std::path::Path;

pub enum AnyRemote<T: TokenSource> {
    Graph(GraphClient<T>),
    ShareCraft(ShareCraftRemote),
}

macro_rules! forward {
    ($self:ident, $r:ident => $call:expr) => {
        match $self {
            AnyRemote::Graph($r) => $call,
            AnyRemote::ShareCraft($r) => $call,
        }
    };
}

impl<T: TokenSource> Remote for AnyRemote<T> {
    async fn delta(&self, drive_id: &str, link: Option<&str>) -> RemoteResult<DeltaPage> {
        forward!(self, r => r.delta(drive_id, link).await)
    }

    async fn download(&self, drive_id: &str, item_id: &str, dest: &Path) -> RemoteResult<Downloaded> {
        forward!(self, r => r.download(drive_id, item_id, dest).await)
    }

    async fn upload(
        &self,
        drive_id: &str,
        target: UploadTarget<'_>,
        src: &Path,
        mtime_ns: Option<i64>,
    ) -> RemoteResult<RemoteItem> {
        forward!(self, r => r.upload(drive_id, target, src, mtime_ns).await)
    }

    async fn create_folder(&self, drive_id: &str, parent_id: &str, name: &str) -> RemoteResult<RemoteItem> {
        forward!(self, r => r.create_folder(drive_id, parent_id, name).await)
    }

    async fn delete(&self, drive_id: &str, item_id: &str, etag: Option<&str>) -> RemoteResult<()> {
        forward!(self, r => r.delete(drive_id, item_id, etag).await)
    }

    async fn move_item(
        &self,
        drive_id: &str,
        item_id: &str,
        new_parent_id: Option<&str>,
        new_name: Option<&str>,
    ) -> RemoteResult<RemoteItem> {
        forward!(self, r => r.move_item(drive_id, item_id, new_parent_id, new_name).await)
    }

    async fn child(&self, drive_id: &str, parent_id: &str, name: &str) -> RemoteResult<Option<RemoteItem>> {
        forward!(self, r => r.child(drive_id, parent_id, name).await)
    }

    async fn item(&self, drive_id: &str, item_id: &str) -> RemoteResult<RemoteItem> {
        forward!(self, r => r.item(drive_id, item_id).await)
    }

    async fn permissions(
        &self,
        drive_id: &str,
        item_ids: &[String],
    ) -> RemoteResult<Vec<(String, RemoteResult<Vec<Permission>>)>> {
        forward!(self, r => r.permissions(drive_id, item_ids).await)
    }

    async fn identity(&self) -> RemoteResult<Identity> {
        forward!(self, r => r.identity().await)
    }

    async fn children(&self, drive_id: &str, parent_id: &str) -> RemoteResult<Vec<RemoteItem>> {
        forward!(self, r => r.children(drive_id, parent_id).await)
    }

    async fn end_run(&self) -> RemoteResult<()> {
        match self {
            AnyRemote::Graph(r) => Remote::end_run(r).await,
            AnyRemote::ShareCraft(r) => Remote::end_run(r).await,
        }
    }
}
