use super::*;
#[allow(unused_variables)]
impl Service {
    pub async fn schedule(&self, owner: &str, message: Doc) -> Result<Doc> {
        todo!()
    }
}
#[allow(unused_variables)]
impl Service {
    pub async fn outbox(&self, owner: &str) -> Result<Vec<Doc>> {
        todo!()
    }
}
#[allow(unused_variables)]
impl Service {
    pub async fn outbox_message(&self, owner: &str, id: &str) -> Result<Doc> {
        todo!()
    }
}
#[allow(unused_variables)]
impl Service {
    pub async fn cancel_send(&self, owner: &str, id: &str) -> Result<()> {
        todo!()
    }
}
#[allow(unused_variables)]
impl Service {
    pub async fn restore_uncertain(&self, owner: &str, id: &str) -> Result<Doc> {
        todo!()
    }
}
