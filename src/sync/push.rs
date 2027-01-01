use super::*;
#[allow(unused_variables)]
impl Service {
    pub async fn push_public_key(&self) -> Result<String> {
        todo!()
    }
}
#[allow(unused_variables)]
impl Service {
    pub async fn push_devices(&self, owner: &str) -> Result<Vec<Doc>> {
        todo!()
    }
}
#[allow(unused_variables)]
impl Service {
    pub async fn save_push_device(
        &self,
        owner: &str,
        session: &str,
        registration: &Doc,
        mailbox_id: &str,
    ) -> Result<Doc> {
        todo!()
    }
}
#[allow(unused_variables)]
impl Service {
    pub async fn remove_push_device(&self, owner: &str, id: &str) -> Result<()> {
        todo!()
    }
}
