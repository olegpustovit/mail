use super::*;
#[allow(unused_variables)]
impl Mailbox {
    pub async fn move_with_validity(&self, from: &imap::Location, target: &str) -> Result<()> {
        todo!()
    }
}
#[allow(unused_variables)]
impl Mailbox {
    pub async fn undo_move(&self, original: &str) -> Result<()> {
        todo!()
    }
}
#[allow(unused_variables)]
impl Mailbox {
    pub async fn snooze(&self, from: &imap::Location, until: Option<Timestamp>) -> Result<()> {
        todo!()
    }
}
#[allow(unused_variables)]
impl Mailbox {
    pub async fn unsnooze(&self, from: &imap::Location) -> Result<()> {
        todo!()
    }
}
