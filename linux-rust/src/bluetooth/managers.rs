use crate::bluetooth::aacp::AACPManager;
use crate::bluetooth::att::ATTManager;
use crate::media_controller::{MediaController, TakeoverPauseCommand};
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;

pub struct DeviceManagers {
    att: Option<Arc<ATTManager>>,
    aacp: Option<Arc<AACPManager>>,
    media_controller: Option<MediaController>,
    takeover_tx: Option<UnboundedSender<TakeoverPauseCommand>>,
}

impl DeviceManagers {
    pub fn with_aacp(
        aacp: Arc<AACPManager>,
        media_controller: MediaController,
        takeover_tx: UnboundedSender<TakeoverPauseCommand>,
    ) -> Self {
        Self {
            att: None,
            aacp: Some(aacp),
            media_controller: Some(media_controller),
            takeover_tx: Some(takeover_tx),
        }
    }

    pub fn with_att(att: Arc<ATTManager>) -> Self {
        Self {
            att: Some(att),
            aacp: None,
            media_controller: None,
            takeover_tx: None,
        }
    }

    pub fn set_aacp(
        &mut self,
        manager: Arc<AACPManager>,
        media_controller: MediaController,
        takeover_tx: UnboundedSender<TakeoverPauseCommand>,
    ) {
        if let Some(old) = &self.aacp {
            old.cancel();
        }
        self.aacp = Some(manager);
        self.media_controller = Some(media_controller);
        self.takeover_tx = Some(takeover_tx);
    }

    pub fn clear_aacp_if_same(&mut self, manager: &Arc<AACPManager>) {
        if self
            .aacp
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, manager))
        {
            self.aacp = None;
            self.media_controller = None;
            self.takeover_tx = None;
        }
    }

    pub fn set_att(&mut self, manager: Arc<ATTManager>) {
        if let Some(old) = &self.att {
            old.cancel();
        }
        self.att = Some(manager);
    }

    pub fn clear_att_if_same(&mut self, manager: &Arc<ATTManager>) {
        if self
            .att
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, manager))
        {
            self.att = None;
        }
    }

    pub fn get_aacp(&self) -> Option<Arc<AACPManager>> {
        self.aacp.clone()
    }

    pub fn get_att(&self) -> Option<Arc<ATTManager>> {
        self.att.clone()
    }

    pub fn get_media_controller(&self) -> Option<MediaController> {
        self.media_controller.clone()
    }

    pub fn get_takeover_tx(&self) -> Option<UnboundedSender<TakeoverPauseCommand>> {
        self.takeover_tx.clone()
    }

    pub fn is_empty(&self) -> bool {
        self.att.is_none() && self.aacp.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_att_cleanup_cannot_remove_replacement() {
        let first = Arc::new(ATTManager::new());
        let replacement = Arc::new(ATTManager::new());
        let mut managers = DeviceManagers::with_att(Arc::clone(&first));
        managers.set_att(Arc::clone(&replacement));

        managers.clear_att_if_same(&first);
        assert!(
            managers
                .get_att()
                .is_some_and(|current| Arc::ptr_eq(&current, &replacement))
        );

        managers.clear_att_if_same(&replacement);
        assert!(managers.get_att().is_none());
    }
}
