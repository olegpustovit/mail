//! Public tool declarations from the Go SDK tools/list transcript.
use super::{Caller, run};
use mote_mcp::{Hints, Tool};

macro_rules! tool {
    ($name:literal,$description:literal,$read:literal,$destroy:literal,$repeat:literal,$schema:literal) => {
        Tool {
            name: $name,
            title: "",
            description: $description,
            input: $schema,
            output: None,
            hints: Hints {
                read_only: $read,
                destructive: $destroy,
                idempotent: $repeat,
                open_world: true,
            },
            streams: false,
            run: |call| Box::pin(run($name, call)),
        }
    };
}

pub(super) static TOOLS: [Tool<Caller>; 15] = [
    tool!(
        "count_emails",
        "Count emails matching filters without fetching content.",
        true,
        false,
        true,
        r#"{"additionalProperties":false,"properties":{"folder":{"default":"INBOX","description":"Folder name or logical role. Use all or * for all folders except trash and junk.","type":"string"},"last_days":{"description":"Only count emails from the last N days.","minimum":1,"type":"number"},"mailbox":{"description":"Omit or pass all or * to use all connected mailboxes, or pass an address from list_mailboxes.","type":"string"},"unread_only":{"default":false,"description":"Only count unread (unseen) emails.","type":"boolean"}},"type":"object"}"#
    ),
    tool!(
        "create_folder",
        "Create a new mailbox folder. Optionally nest under a parent folder.",
        false,
        false,
        false,
        r#"{"additionalProperties":false,"properties":{"mailbox":{"description":"Mailbox address from list_mailboxes. Omit to use the primary or first connected mailbox.","type":"string"},"name":{"description":"Name of the new folder.","minLength":1,"type":"string"},"parent":{"description":"Parent folder path for nesting. Omit for top-level folder.","type":"string"}},"required":["name"],"type":"object"}"#
    ),
    tool!(
        "delete_email",
        "Delete an email. By default moves to trash. Set permanent=true for immediate removal.",
        false,
        true,
        true,
        r#"{"additionalProperties":false,"properties":{"email_id":{"description":"Email UID to delete.","minLength":1,"type":"string"},"folder":{"default":"INBOX","description":"Mailbox folder containing the email.","type":"string"},"mailbox":{"description":"Mailbox address from list_mailboxes. Omit to use the primary or first connected mailbox.","type":"string"},"permanent":{"default":false,"description":"Permanently expunge the email instead of moving to trash. This cannot be undone.","type":"boolean"}},"required":["email_id"],"type":"object"}"#
    ),
    tool!(
        "delete_folder",
        "Delete a mailbox folder. Refuses if the folder contains emails unless force=true.",
        false,
        true,
        false,
        r#"{"additionalProperties":false,"properties":{"force":{"default":false,"description":"Delete even if the folder contains emails. All contained emails will be lost.","type":"boolean"},"mailbox":{"description":"Mailbox address from list_mailboxes. Omit to use the primary or first connected mailbox.","type":"string"},"name":{"description":"Folder name to delete.","minLength":1,"type":"string"}},"required":["name"],"type":"object"}"#
    ),
    tool!(
        "draft_email",
        "Save an email as a draft in the Drafts folder for later review and sending.",
        false,
        false,
        false,
        r#"{"additionalProperties":false,"properties":{"bcc":{"description":"BCC email address (string) or JSON array of addresses.","oneOf":[{"minLength":1,"type":"string"},{"items":{"type":"string"},"type":"array"}]},"body":{"description":"Email body content.","minLength":1,"type":"string"},"cc":{"description":"CC email address (string) or JSON array of addresses.","oneOf":[{"minLength":1,"type":"string"},{"items":{"type":"string"},"type":"array"}]},"folder":{"default":"INBOX","description":"Folder containing the original email for reply drafts.","type":"string"},"html":{"default":false,"description":"Set true if body contains HTML.","type":"boolean"},"mailbox":{"description":"Mailbox address from list_mailboxes. Omit to use the primary or first connected mailbox.","type":"string"},"reply_to_id":{"description":"Email UID of the original message if creating a reply draft.","type":"string"},"subject":{"description":"Email subject line.","minLength":1,"type":"string"},"to":{"description":"Recipient email address (string) or JSON array of addresses.","oneOf":[{"minLength":1,"type":"string"},{"items":{"type":"string"},"type":"array"}]}},"required":["to","subject","body"],"type":"object"}"#
    ),
    tool!(
        "flag_email",
        "Set or remove flags on an email.",
        false,
        false,
        true,
        r#"{"additionalProperties":false,"properties":{"color":{"description":"Optional flag color.","enum":["red","orange","yellow","green","blue","purple"],"type":"string"},"email_id":{"description":"Email UID to flag.","minLength":1,"type":"string"},"flag":{"description":"Flag type to set. Use 'none' to remove all flags.","enum":["follow-up","important","deadline","none"],"type":"string"},"folder":{"default":"INBOX","description":"Mailbox folder containing the email.","type":"string"},"mailbox":{"description":"Mailbox address from list_mailboxes. Omit to use the primary or first connected mailbox.","type":"string"}},"required":["email_id","flag"],"type":"object"}"#
    ),
    tool!(
        "get_attachment",
        "Download an email attachment by filename. Returns base64-encoded content. Server filesystem paths are unavailable.",
        true,
        false,
        true,
        r#"{"additionalProperties":false,"properties":{"email_id":{"description":"Email UID containing the attachment.","minLength":1,"type":"string"},"filename":{"description":"Exact filename of the attachment.","minLength":1,"type":"string"},"folder":{"default":"INBOX","description":"Mailbox folder containing the email.","type":"string"},"mailbox":{"description":"Mailbox address from list_mailboxes. Omit to use the primary or first connected mailbox.","type":"string"},"save_path":{"description":"Unsupported on this server; omit to receive base64-encoded content.","type":"string"}},"required":["email_id","filename"],"type":"object"}"#
    ),
    tool!(
        "get_email",
        "Fetch full email content by ID. Use search_emails to find the email ID, folder, and mailbox. Returns full message content and attachment metadata.",
        true,
        false,
        true,
        r#"{"additionalProperties":false,"properties":{"email_id":{"description":"Email UID from search_emails results.","minLength":1,"type":"string"},"folder":{"default":"INBOX","description":"Mailbox folder containing the email.","type":"string"},"mailbox":{"description":"Mailbox address from list_mailboxes. Omit to use the primary or first connected mailbox.","type":"string"}},"required":["email_id"],"type":"object"}"#
    ),
    tool!(
        "list_folders",
        "List folders for one or all connected mailboxes.",
        true,
        false,
        true,
        r#"{"additionalProperties":false,"properties":{"mailbox":{"description":"Omit or pass all or * to use all connected mailboxes, or pass an address from list_mailboxes.","type":"string"}},"type":"object"}"#
    ),
    tool!(
        "list_mailboxes",
        "List connected mailbox addresses and providers.",
        true,
        false,
        true,
        r#"{"additionalProperties":false,"properties":{},"type":"object"}"#
    ),
    tool!(
        "mark_read",
        "Mark an email as read (seen) or unread (unseen).",
        false,
        false,
        true,
        r#"{"additionalProperties":false,"properties":{"email_id":{"description":"Email UID to mark.","minLength":1,"type":"string"},"folder":{"default":"INBOX","description":"Mailbox folder containing the email.","type":"string"},"mailbox":{"description":"Mailbox address from list_mailboxes. Omit to use the primary or first connected mailbox.","type":"string"},"read":{"default":true,"description":"true to mark as read, false to mark as unread.","type":"boolean"}},"required":["email_id"],"type":"object"}"#
    ),
    tool!(
        "move_email",
        "Move an email from one folder to another.",
        false,
        true,
        true,
        r#"{"additionalProperties":false,"properties":{"email_id":{"description":"Email UID to move.","minLength":1,"type":"string"},"from_folder":{"default":"INBOX","description":"Source mailbox folder.","type":"string"},"mailbox":{"description":"Mailbox address from list_mailboxes. Omit to use the primary or first connected mailbox.","type":"string"},"to_folder":{"description":"Destination mailbox folder.","minLength":1,"type":"string"}},"required":["email_id","to_folder"],"type":"object"}"#
    ),
    tool!(
        "reply_email",
        "Reply to an existing email. Automatically sets In-Reply-To/References headers and Re: subject prefix. Calling twice sends duplicate replies.",
        false,
        false,
        false,
        r#"{"additionalProperties":false,"properties":{"body":{"description":"Reply body content. Plain text by default; set html=true for HTML.","minLength":1,"type":"string"},"email_id":{"description":"Email UID of the message being replied to.","minLength":1,"type":"string"},"folder":{"default":"INBOX","description":"Mailbox folder containing the original email.","type":"string"},"html":{"default":false,"description":"Set true if body contains HTML.","type":"boolean"},"mailbox":{"description":"Mailbox address from list_mailboxes. Omit to use the primary or first connected mailbox.","type":"string"},"reply_all":{"default":false,"description":"Reply to all original recipients (To + CC) instead of just the sender.","type":"boolean"}},"required":["email_id","body"],"type":"object"}"#
    ),
    tool!(
        "search_emails",
        "Search and list emails with optional filters. Use list_folders first to discover valid folder names. Returns each email's id (use with get_email), from, to, subject, date, and unread status.",
        true,
        false,
        true,
        r#"{"additionalProperties":false,"properties":{"before":{"description":"End date filter in RFC 3339 format.","type":"string"},"folder":{"default":"INBOX","description":"Folder name or logical role (inbox, sent, drafts, archive, trash, junk). Use all or * for all folders except trash and junk.","type":"string"},"last_days":{"default":30,"description":"Only return emails from the last N days. Ignored if 'since' is provided.","minimum":1,"type":"number"},"limit":{"default":50,"description":"Maximum number of emails to return. Most recent emails are returned first.","maximum":200,"minimum":1,"type":"number"},"mailbox":{"description":"Omit or pass all or * to use all connected mailboxes, or pass an address from list_mailboxes.","type":"string"},"offset":{"default":0,"description":"Number of most-recent matching emails to skip (for pagination). Use with limit to page through results.","minimum":0,"type":"number"},"query":{"description":"Search term to find in subject and body text","type":"string"},"since":{"description":"Start date filter in RFC 3339 format. Overrides last_days.","type":"string"},"unread_only":{"default":false,"description":"Only return unread (unseen) emails.","type":"boolean"}},"type":"object"}"#
    ),
    tool!(
        "send_email",
        "Compose and send a new email via SMTP. Calling twice will send duplicate emails.",
        false,
        false,
        false,
        r#"{"additionalProperties":false,"properties":{"bcc":{"description":"BCC email address (string) or JSON array of addresses.","oneOf":[{"minLength":1,"type":"string"},{"items":{"type":"string"},"type":"array"}]},"body":{"description":"Email body content. Plain text by default; set html=true for HTML.","minLength":1,"type":"string"},"cc":{"description":"CC email address (string) or JSON array of addresses.","oneOf":[{"minLength":1,"type":"string"},{"items":{"type":"string"},"type":"array"}]},"html":{"default":false,"description":"Set true if body contains HTML. A plain text version is auto-generated.","type":"boolean"},"mailbox":{"description":"Mailbox address from list_mailboxes. Omit to use the primary or first connected mailbox.","type":"string"},"subject":{"description":"Email subject line.","minLength":1,"type":"string"},"to":{"description":"Recipient email address (string) or JSON array of addresses.","oneOf":[{"minLength":1,"type":"string"},{"items":{"type":"string"},"type":"array"}]}},"required":["to","subject","body"],"type":"object"}"#
    ),
];
