package imap

import (
	"bytes"
	"cmp"
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"io"
	"math"
	"net"
	netmail "net/mail"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/emersion/go-imap"
	"github.com/emersion/go-imap/client"
	message "github.com/emersion/go-message/mail"
	"github.com/google/uuid"
	"github.com/olegpustovit/mail/internal/mailmessage"
	"github.com/olegpustovit/mail/internal/mailprovider"
)

const (
	imapPort       = "993"
	timeout        = 30 * time.Second
	maxMessageSize = 20 << 20
)

func parseUID(id string) (uint32, error) {
	uid, err := strconv.ParseUint(id, 10, 32)
	if err != nil || uid == 0 {
		return 0, fmt.Errorf("invalid email ID %q: expected a positive numeric UID", id)
	}
	return uint32(uid), nil
}

// Client handles authenticated IMAP commands for a hosted mailbox.
type Client struct {
	mu       sync.Mutex
	client   *client.Client
	username string
	provider mailprovider.Provider
}

// Email represents a complete email message
type Email struct {
	ID              string            `json:"id"`
	From            string            `json:"from"`
	To              []string          `json:"to"`
	CC              []string          `json:"cc"`
	BCC             []string          `json:"bcc"`
	Subject         string            `json:"subject"`
	Date            time.Time         `json:"date"`
	BodyPlain       string            `json:"bodyPlain,omitempty"`
	BodyHTML        string            `json:"bodyHTML,omitempty"`
	InlineImages    map[string][]byte `json:"inlineImages,omitempty"`
	Snippet         string            `json:"snippet,omitempty"`
	Unread          bool              `json:"unread"`
	FlagColor       string            `json:"flagColor,omitempty"`
	UIDValidity     uint32            `json:"uidValidity"`
	Attachments     []Attachment      `json:"attachments,omitempty"`
	HasAttachments  bool              `json:"hasAttachments,omitempty"`
	MessageID       string            `json:"messageId,omitempty"`
	References      []string          `json:"references,omitempty"`
	Folder          string            `json:"folder,omitempty"`
	Mailbox         string            `json:"mailbox,omitempty"`
	Provider        string            `json:"provider,omitempty"`
	ThreadID        string            `json:"threadId,omitempty"`
	Flags           []string          `json:"flags,omitempty"`
	Size            int64             `json:"size,omitempty"`
	ModSeq          uint64            `json:"modSeq,omitempty"`
	ListID          string            `json:"listId,omitempty"`
	Unsubscribe     string            `json:"unsubscribe,omitempty"`
	UnsubscribePost string            `json:"unsubscribePost,omitempty"`
	AutoSubmitted   string            `json:"autoSubmitted,omitempty"`
}

// CompareEmailDate orders search results newest first, with stable location tie-breakers.
func CompareEmailDate(a, b Email) int {
	if date := b.Date.Compare(a.Date); date != 0 {
		return date
	}
	if mailbox := cmp.Compare(a.Mailbox, b.Mailbox); mailbox != 0 {
		return mailbox
	}
	if folder := cmp.Compare(a.Folder, b.Folder); folder != 0 {
		return folder
	}
	return cmp.Compare(a.ID, b.ID)
}

// Attachment represents an email attachment
type Attachment struct {
	Filename string `json:"filename"`
	Size     int64  `json:"size"`
}

// AttachmentData contains full attachment data including content
type AttachmentData struct {
	Filename string
	Content  []byte
	MIMEType string
	Size     int64
}

// DraftOptions contains options for saving drafts
type DraftOptions struct {
	CC              []string
	BCC             []string
	HTML            bool
	ReplyToID       string
	Folder          string
	ReplaceID       string
	ReplaceValidity uint32
	ReplyValidity   uint32
	Attachments     []mailmessage.Attachment
}

// DraftSavedError means the new draft exists; retrying as a new draft would duplicate it.
type DraftSavedError struct {
	ID  string
	Err error
}

func (e *DraftSavedError) Error() string {
	return "draft saved, but replacing its previous version failed: " + e.Err.Error()
}
func (e *DraftSavedError) Unwrap() error { return e.Err }

// EmailFilters contains filter options for searching emails
type SearchPage struct {
	Messages    []Email
	Total       int
	NextUID     uint32
	UIDValidity uint32
}

type EmailFilters struct {
	BeforeUID        uint32
	ExpectedValidity uint32
	Advanced         bool
	SortByDate       bool // Page by message date rather than arrival (UID) order.
	LastDays         int
	Since            *time.Time
	Before           *time.Time
	UnreadOnly       bool
	Limit            int
	Offset           int
}

// NewClient creates a new IMAP client configured for iCloud
func NewClient(email, password string) (*Client, error) {
	return NewClientContext(context.Background(), email, password)
}

// NewClientContext bounds connection setup and closes the wire immediately when
// an owner operation is cancelled, including greeting, login and initial select.
func NewClientContext(ctx context.Context, email, password string) (*Client, error) {
	return NewClientForProvider(ctx, mailprovider.ICloud, email, password)
}

// NewClientForProvider opens an IMAP command connection using the selected provider's app password.
func NewClientForProvider(ctx context.Context, provider mailprovider.Provider, email, password string) (*Client, error) {
	wire, err := dialProviderIMAP(ctx, provider)
	if err != nil {
		return nil, fmt.Errorf("connect IMAP: %w", err)
	}
	return newClientConnection(ctx, wire, provider, email, password)
}

func dialProviderIMAP(ctx context.Context, provider mailprovider.Provider) (net.Conn, error) {
	host := provider.IMAPHost()
	if host == "" {
		return nil, fmt.Errorf("unsupported mail provider %q", provider)
	}
	dialer := tls.Dialer{NetDialer: &net.Dialer{Timeout: timeout}, Config: &tls.Config{ServerName: host, MinVersion: tls.VersionTLS12}}
	return dialer.DialContext(ctx, "tcp", net.JoinHostPort(host, imapPort))
}

func newClientConnection(ctx context.Context, wire net.Conn, provider mailprovider.Provider, email, password string) (*Client, error) {
	done := make(chan struct{})
	stop := context.AfterFunc(ctx, func() { _ = wire.Close(); close(done) })
	defer func() {
		if !stop() {
			<-done
		}
	}()
	c, err := client.New(wire)
	if err != nil {
		_ = wire.Close()
		return nil, fmt.Errorf("IMAP greeting: %w", err)
	}
	c.Timeout = timeout
	if err = c.Login(email, password); err == nil {
		_, err = c.Select("INBOX", false)
	}
	if err == nil {
		err = ctx.Err()
	}
	if err != nil {
		_ = c.Terminate()
		return nil, errors.New("IMAP authentication/setup failed")
	}
	return &Client{client: c, username: email, provider: provider}, nil
}

// Abort interrupts a borrowed command without waiting on the command mutex.
// The underlying client supports concurrent termination, as its context-aware
// command helpers already require. Its pointer is immutable after construction.
func (c *Client) Abort() error {
	if c.client == nil {
		return nil
	}
	return c.client.Terminate()
}

// Close closes the IMAP connection
func (c *Client) Close() error {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.client != nil {
		return c.client.Logout()
	}
	return nil
}

func (c *Client) Closed() bool {
	if c.client == nil {
		return true
	}
	select {
	case <-c.client.LoggedOut():
		return true
	default:
		return false
	}
}

func (c *Client) KeepAlive(ctx context.Context) error {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.client == nil || c.Closed() {
		return errors.New("IMAP connection is closed")
	}
	defer c.terminateOnCancel(ctx)()
	return c.client.Noop()
}

// ListFolders lists all available mailboxes/folders
func (c *Client) ListFolders(ctx context.Context) ([]string, error) {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.listFolders()
}

// ListFolderInfo returns selectable folders and provider-specific roles from IMAP LIST.
func (c *Client) ListFolderInfo(ctx context.Context) ([]FolderInfo, error) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	defer c.terminateOnCancel(ctx)()
	rows, err := c.listMailboxes()
	if err != nil {
		return nil, err
	}
	roles := SyncClient{provider: c.provider}
	folders := make([]FolderInfo, 0, len(rows))
	for _, row := range rows {
		if slices.ContainsFunc(row.Attributes, func(attr string) bool { return strings.EqualFold(attr, imap.NoSelectAttr) }) {
			continue
		}
		folders = append(folders, FolderInfo{Name: row.Name, Role: roles.folderRole(row.Name, row.Attributes)})
	}
	return folders, nil
}

func (c *Client) UIDValidity(ctx context.Context, folder string) (uint32, error) {
	if err := ctx.Err(); err != nil {
		return 0, err
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	status, err := c.client.Status(folder, []imap.StatusItem{imap.StatusUidValidity})
	if err != nil {
		return 0, fmt.Errorf("read mailbox UIDVALIDITY: %w", err)
	}
	return status.UidValidity, nil
}

// listFolders is the internal implementation (caller must hold c.mu)
func (c *Client) listFolders() ([]string, error) {
	mailboxes, err := c.listMailboxes()
	if err != nil {
		return nil, fmt.Errorf("failed to list folders: %w", err)
	}
	folders := make([]string, 0, len(mailboxes))
	for _, mailbox := range mailboxes {
		folders = append(folders, mailbox.Name)
	}
	return folders, nil
}

func (c *Client) listMailboxes() ([]*imap.MailboxInfo, error) {
	mailboxes := make(chan *imap.MailboxInfo, 10)
	done := make(chan error, 1)
	go func() { done <- c.client.List("", "*", mailboxes) }()
	var folders []*imap.MailboxInfo
	for mailbox := range mailboxes {
		folders = append(folders, mailbox)
	}
	return folders, <-done
}

// SearchEmails searches for emails in a folder with filters
func (c *Client) SearchEmails(ctx context.Context, folder, query string, filters EmailFilters) ([]Email, int, error) {
	return c.searchEmails(ctx, folder, query, filters, nil)
}
func (c *Client) SearchPage(ctx context.Context, folder, query string, filters EmailFilters) (SearchPage, error) {
	var page SearchPage
	rows, total, err := c.searchEmails(ctx, folder, query, filters, &page)
	page.Messages = rows
	page.Total = total
	return page, err
}
func (c *Client) searchEmails(ctx context.Context, folder, query string, filters EmailFilters, progress *SearchPage) ([]Email, int, error) {
	c.mu.Lock()
	defer c.mu.Unlock()

	if err := ctx.Err(); err != nil {
		return nil, 0, err
	}
	finished := make(chan struct{})
	stop := context.AfterFunc(ctx, func() { _ = c.client.Terminate(); close(finished) })
	defer func() {
		if !stop() {
			<-finished
		}
	}()
	var parsed Query
	if filters.Advanced {
		var err error
		parsed, err = ParseQuery(query)
		if err != nil {
			return nil, 0, err
		}
	}

	// Select the mailbox
	mailbox, err := c.client.Select(folder, false)
	if err != nil {
		return nil, 0, fmt.Errorf("failed to select folder %s: %w", folder, err)
	}

	if filters.ExpectedValidity != 0 && filters.ExpectedValidity != mailbox.UidValidity {
		return nil, 0, ErrLocationChanged
	}
	if progress != nil {
		progress.UIDValidity = mailbox.UidValidity
	}
	if filters.BeforeUID == 1 {
		return []Email{}, 0, nil
	}

	// Build search criteria
	criteria := imap.NewSearchCriteria()

	// Apply date filters
	if filters.Since != nil {
		criteria.Since = *filters.Since
	} else if filters.LastDays > 0 {
		since := time.Now().AddDate(0, 0, -filters.LastDays)
		criteria.Since = since
	}

	if filters.Before != nil {
		criteria.Before = *filters.Before
	}

	// Apply unread filter
	if filters.UnreadOnly {
		criteria.WithoutFlags = []string{imap.SeenFlag}
	}

	// Apply text search if provided
	if filters.Advanced {
		parsed.apply(criteria)
	} else if query != "" {
		criteria.Text = []string{query}
	}

	if filters.BeforeUID > 1 {
		criteria.Uid = new(imap.SeqSet)
		criteria.Uid.AddRange(1, filters.BeforeUID-1)
	}

	// Search for messages
	uids, err := c.client.UidSearch(criteria)
	if err != nil {
		return nil, 0, fmt.Errorf("failed to search emails: %w", err)
	}

	total := len(uids)
	if total == 0 {
		return []Email{}, 0, nil
	}

	if filters.Offset >= total {
		return []Email{}, total, nil
	}
	if !filters.SortByDate {
		// SearchPage cursors use arrival order (ascending UIDs).
		uids = uids[:len(uids)-max(filters.Offset, 0)]
		if filters.Limit > 0 && len(uids) > filters.Limit {
			uids = uids[len(uids)-filters.Limit:]
		}
		if progress != nil && filters.Limit > 0 && total > filters.Offset+len(uids) {
			progress.NextUID = uids[0]
		}
	}

	// Create sequence set
	seqSet := new(imap.SeqSet)
	seqSet.AddNum(uids...)

	// Fetch envelope and flags for the messages
	messages := make(chan *imap.Message, 10)
	done := make(chan error, 1)
	go func() {
		done <- c.client.UidFetch(seqSet, []imap.FetchItem{imap.FetchEnvelope, imap.FetchFlags, imap.FetchUid, imap.FetchBodyStructure}, messages)
	}()

	emails := []Email{}
	for msg := range messages {
		email := c.parseMessageData(msg)
		if email != nil {
			email.UIDValidity = mailbox.UidValidity
			if !filters.Advanced || parsed.MatchesMetadata(*email) {
				emails = append(emails, *email)
			}
		}
	}

	if err := <-done; err != nil {
		return nil, 0, fmt.Errorf("failed to fetch messages: %w", err)
	}

	if filters.SortByDate {
		slices.SortFunc(emails, CompareEmailDate)
		start := min(max(filters.Offset, 0), len(emails))
		end := len(emails)
		if filters.Limit > 0 {
			end = start + min(filters.Limit, end-start)
		}
		emails = emails[start:end]
	}
	return emails, total, nil
}

func (c *Client) terminateOnCancel(ctx context.Context) func() {
	finished := make(chan struct{})
	stop := context.AfterFunc(ctx, func() { _ = c.client.Terminate(); close(finished) })
	return func() {
		if !stop() {
			<-finished
		}
	}
}

// SearchFolderPage merges date-ordered folder results when the search spans folders.
func SearchFolderPage(ctx context.Context, folders []string, query string, filters EmailFilters, search func(context.Context, string, string, EmailFilters) ([]Email, int, error)) ([]Email, int, error) {
	page := filters
	if len(folders) > 1 {
		page.Offset = 0
		page.SortByDate = true
		if page.Limit > 0 {
			page.Limit += min(max(filters.Offset, 0), math.MaxInt-page.Limit)
		}
	}
	emails := []Email{}
	total := 0
	for _, folder := range folders {
		rows, count, err := search(ctx, folder, query, page)
		if err != nil {
			return nil, 0, err
		}
		for _, row := range rows {
			row.Folder = folder
			emails = append(emails, row)
		}
		total += count
	}
	if len(folders) > 1 {
		slices.SortFunc(emails, CompareEmailDate)
		start := min(max(filters.Offset, 0), len(emails))
		end := len(emails)
		if filters.Limit > 0 {
			end = start + min(filters.Limit, end-start)
		}
		emails = emails[start:end]
	}
	return emails, total, nil
}

// GetEmail retrieves a full email by UID
func (c *Client) GetEmail(ctx context.Context, folder, emailID string) (*Email, error) {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.getEmail(folder, emailID)
}

// getEmail is the internal implementation (caller must hold c.mu)
func (c *Client) getEmail(folder, emailID string) (*Email, error) {
	// Select the mailbox
	mailbox, err := c.client.Select(folder, false)
	if err != nil {
		return nil, fmt.Errorf("failed to select folder %s: %w", folder, err)
	}

	// Parse UID
	uid, err := parseUID(emailID)
	if err != nil {
		return nil, err
	}

	// Create sequence set
	seqSet := new(imap.SeqSet)
	seqSet.AddNum(uid)

	// Read headers from the raw message because iCloud can return malformed ENVELOPE strings.
	messages := make(chan *imap.Message, 1)
	done := make(chan error, 1)
	section := &imap.BodySectionName{Peek: true, Partial: []int{0, maxMessageSize + 1}}
	go func() {
		done <- c.client.UidFetch(seqSet, []imap.FetchItem{imap.FetchFlags, imap.FetchUid, section.FetchItem()}, messages)
	}()

	msg := <-messages
	if err := <-done; err != nil {
		return nil, fmt.Errorf("failed to fetch message: %w", err)
	}
	if msg == nil {
		return nil, fmt.Errorf("email not found")
	}
	email := &Email{
		ID:          strconv.FormatUint(uint64(msg.Uid), 10),
		UIDValidity: mailbox.UidValidity,
		Unread:      !slices.Contains(msg.Flags, imap.SeenFlag),
		FlagColor:   flagColor(msg.Flags),
	}
	var literal imap.Literal
	for _, body := range msg.Body {
		literal = body
		break
	}
	if literal == nil {
		return nil, fmt.Errorf("failed to get message body")
	}
	body, err := readBoundedBody(literal)
	if err != nil {
		return nil, err
	}
	if err := c.parseEmailBody(email, bytes.NewReader(body)); err != nil {
		return nil, fmt.Errorf("failed to parse email body: %w", err)
	}

	return email, nil
}

// CountEmails counts emails matching filters
func (c *Client) CountEmails(ctx context.Context, folder string, filters EmailFilters) (int, error) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if err := ctx.Err(); err != nil {
		return 0, err
	}
	defer c.terminateOnCancel(ctx)()
	return c.countEmails(folder, filters)
}

// countEmails is the internal implementation (caller must hold c.mu)
func (c *Client) countEmails(folder string, filters EmailFilters) (int, error) {
	// Select the mailbox
	if _, err := c.client.Select(folder, false); err != nil {
		return 0, fmt.Errorf("failed to select folder %s: %w", folder, err)
	}

	// Build search criteria
	criteria := imap.NewSearchCriteria()

	if filters.Since != nil {
		criteria.Since = *filters.Since
	} else if filters.LastDays > 0 {
		since := time.Now().AddDate(0, 0, -filters.LastDays)
		criteria.Since = since
	}

	if filters.Before != nil {
		criteria.Before = *filters.Before
	}

	if filters.UnreadOnly {
		criteria.WithoutFlags = []string{imap.SeenFlag}
	}

	// Search for messages
	uids, err := c.client.UidSearch(criteria)
	if err != nil {
		return 0, fmt.Errorf("failed to search emails: %w", err)
	}

	return len(uids), nil
}

// MarkRead marks an email as read or unread
func (c *Client) MarkRead(ctx context.Context, folder, emailID string, read bool) error {
	c.mu.Lock()
	defer c.mu.Unlock()

	// Select the mailbox
	if _, err := c.client.Select(folder, false); err != nil {
		return fmt.Errorf("failed to select folder %s: %w", folder, err)
	}

	// Parse UID
	uid, err := parseUID(emailID)
	if err != nil {
		return err
	}

	// Create sequence set
	seqSet := new(imap.SeqSet)
	seqSet.AddNum(uid)

	// Store flags
	var item imap.StoreItem
	if read {
		item = imap.FormatFlagsOp(imap.AddFlags, true)
	} else {
		item = imap.FormatFlagsOp(imap.RemoveFlags, true)
	}

	flags := []interface{}{imap.SeenFlag}
	if err := c.client.UidStore(seqSet, item, flags, nil); err != nil {
		return fmt.Errorf("failed to mark email: %w", err)
	}

	return nil
}

// MoveEmail moves an email from one folder to another
func (c *Client) MoveEmail(ctx context.Context, fromFolder, toFolder, emailID string) error {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.moveEmail(fromFolder, toFolder, emailID)
}

// moveEmail is the internal implementation (caller must hold c.mu)
func (c *Client) moveEmail(fromFolder, toFolder, emailID string) error {
	// Select the source mailbox
	box, err := c.client.Select(fromFolder, false)
	if err != nil {
		return fmt.Errorf("failed to select folder %s: %w", fromFolder, err)
	}

	marker := "$TerminalMail_" + uuid.NewString()
	location, err := c.relocate(Location{Folder: fromFolder, ID: emailID, Validity: box.UidValidity}, toFolder, marker)
	if err != nil {
		return fmt.Errorf("failed to move email: %w", err)
	}
	return c.clearMoveMarker(location, marker)
}

// DeleteEmail deletes an email (moves to trash or permanently deletes)
func (c *Client) DeleteEmail(ctx context.Context, folder, emailID string, permanent bool) error {
	c.mu.Lock()
	defer c.mu.Unlock()

	if permanent {
		// Select the mailbox
		if _, err := c.client.Select(folder, false); err != nil {
			return fmt.Errorf("failed to select folder %s: %w", folder, err)
		}

		// Parse UID
		uid, err := parseUID(emailID)
		if err != nil {
			return err
		}

		// Create sequence set
		seqSet := new(imap.SeqSet)
		seqSet.AddNum(uid)

		// UID EXPUNGE prevents removing other messages marked deleted by another client.
		supported, err := c.client.Support("UIDPLUS")
		if err != nil {
			return fmt.Errorf("failed to check UIDPLUS support: %w", err)
		}
		if !supported {
			return fmt.Errorf("server does not support safe permanent deletion (UIDPLUS required)")
		}

		// Mark as deleted
		item := imap.FormatFlagsOp(imap.AddFlags, true)
		flags := []interface{}{imap.DeletedFlag}
		if err := c.client.UidStore(seqSet, item, flags, nil); err != nil {
			return fmt.Errorf("failed to mark email as deleted: %w", err)
		}

		// Expunge to permanently delete
		if err := c.expungeUID(uid); err != nil {
			return fmt.Errorf("failed to expunge: %w", err)
		}
	} else {
		if c.provider == mailprovider.Gmail {
			trash, err := c.gmailSpecialUseFolder(imap.TrashAttr)
			if err != nil {
				return err
			}
			return c.moveEmail(folder, trash, emailID)
		}
		// Move to Trash folder (use internal moveEmail to avoid deadlock)
		trashFolder := "Deleted Messages"
		if err := c.moveEmail(folder, trashFolder, emailID); err != nil {
			// Try alternate trash folder name
			trashFolder = "Trash"
			if err := c.moveEmail(folder, trashFolder, emailID); err != nil {
				return fmt.Errorf("failed to move to trash: %w", err)
			}
		}
	}

	return nil
}

// expungeUID removes only the requested deleted message; EXPUNGE would remove every deleted message in the mailbox.
func (c *Client) expungeUID(uid uint32) error {
	seqSet := new(imap.SeqSet)
	seqSet.AddNum(uid)
	status, err := c.client.Execute(&imap.Command{Name: "UID", Arguments: []interface{}{imap.RawString("EXPUNGE"), seqSet}}, nil)
	if err != nil {
		return err
	}
	return status.Err()
}

// parseMessageData parses IMAP message data into Email struct
func (c *Client) parseMessageData(msg *imap.Message) *Email {
	if msg.Envelope == nil {
		return nil
	}

	// Check if message has Seen flag
	unread := true
	for _, flag := range msg.Flags {
		if flag == imap.SeenFlag {
			unread = false
			break
		}
	}

	email := &Email{
		ID:      fmt.Sprintf("%d", msg.Uid),
		Subject: msg.Envelope.Subject,
		Date:    msg.Envelope.Date,
		Unread:  unread,
	}

	email.FlagColor = flagColor(msg.Flags)

	if msg.BodyStructure != nil {
		msg.BodyStructure.Walk(func(_ []int, part *imap.BodyStructure) bool {
			if filename, err := part.Filename(); err == nil && filename != "" {
				email.Attachments = append(email.Attachments, Attachment{Filename: filename, Size: int64(part.Size)})
			}
			return true
		})
	}

	// Parse From
	if len(msg.Envelope.From) > 0 {
		email.From = formatAddress(msg.Envelope.From[0])
	}

	// Parse To
	email.To = make([]string, 0, len(msg.Envelope.To))
	for _, addr := range msg.Envelope.To {
		email.To = append(email.To, formatAddress(addr))
	}

	// Parse CC
	email.CC = make([]string, 0, len(msg.Envelope.Cc))
	for _, addr := range msg.Envelope.Cc {
		email.CC = append(email.CC, formatAddress(addr))
	}

	// Parse BCC
	email.BCC = make([]string, 0, len(msg.Envelope.Bcc))
	for _, addr := range msg.Envelope.Bcc {
		email.BCC = append(email.BCC, formatAddress(addr))
	}

	// Store Message-ID
	email.MessageID = msg.Envelope.MessageId

	// Parse In-Reply-To and References
	if msg.Envelope.InReplyTo != "" {
		email.References = append(email.References, msg.Envelope.InReplyTo)
	}

	// Create snippet from subject for preview.
	if len(email.Subject) > 200 {
		email.Snippet = email.Subject[:197] + "..."
	} else {
		email.Snippet = email.Subject
	}

	return email
}

// parseEmailBody parses the email body and attachments
func (c *Client) parseEmailBody(email *Email, rawMessage io.Reader) error {
	// CreateReader needs the top-level MIME headers to resolve content type and boundary.
	mr, err := message.CreateReader(rawMessage)
	if err != nil {
		return fmt.Errorf("failed to create message reader: %w", err)
	}

	email.Subject, _ = mr.Header.Subject()
	email.Date, _ = mr.Header.Date()
	email.MessageID, _ = mr.Header.MessageID()
	email.References, _ = mr.Header.MsgIDList("In-Reply-To")
	from, _ := mr.Header.AddressList("From")
	if len(from) > 0 {
		email.From = formatMIMEAddress(from[0])
	}
	email.To = mimeAddresses(&mr.Header, "To")
	email.CC = mimeAddresses(&mr.Header, "Cc")
	email.BCC = mimeAddresses(&mr.Header, "Bcc")

	if err := c.processMessagePart(email, mr); err != nil {
		return err
	}

	email.Snippet = email.Subject
	if email.BodyPlain != "" {
		email.Snippet = strings.TrimSpace(email.BodyPlain)
	}
	if len(email.Snippet) > 200 {
		email.Snippet = email.Snippet[:197] + "..."
	}
	return nil
}

func mimeAddresses(header *message.Header, field string) []string {
	addresses, _ := header.AddressList(field)
	formatted := make([]string, 0, len(addresses))
	for _, address := range addresses {
		formatted = append(formatted, formatMIMEAddress(address))
	}
	return formatted
}

func formatMIMEAddress(address *message.Address) string {
	if address.Name == "" {
		return address.Address
	}
	return address.Name + " <" + address.Address + ">"
}

func readBoundedBody(body io.Reader) ([]byte, error) {
	data, err := io.ReadAll(io.LimitReader(body, maxMessageSize+1))
	if err != nil {
		return nil, fmt.Errorf("failed to read email body: %w", err)
	}
	if len(data) > maxMessageSize {
		return nil, fmt.Errorf("email message exceeds maximum size of %d bytes", maxMessageSize)
	}
	return data, nil
}

// processMessagePart recursively processes message parts
func (c *Client) processMessagePart(email *Email, mr *message.Reader) error {
	for {
		part, err := mr.NextPart()
		if err == io.EOF {
			break
		}
		if err != nil {
			return fmt.Errorf("failed to read message part: %w", err)
		}

		switch h := part.Header.(type) {
		case *message.InlineHeader:
			contentType, _, _ := h.ContentType()
			body, err := io.ReadAll(part.Body)
			if err != nil {
				return fmt.Errorf("failed to read message body part: %w", err)
			}

			if strings.HasPrefix(contentType, "text/plain") {
				email.BodyPlain = string(body)
			} else if strings.HasPrefix(contentType, "text/html") {
				email.BodyHTML = string(body)
			}
			if id := strings.Trim(h.Get("Content-ID"), "<>"); id != "" && strings.HasPrefix(contentType, "image/") {
				if email.InlineImages == nil {
					email.InlineImages = map[string][]byte{}
				}
				email.InlineImages[id] = body
			}

		case *message.AttachmentHeader:
			filename, _ := h.Filename()
			if id := strings.Trim(h.Get("Content-ID"), "<>"); id != "" {
				body, err := io.ReadAll(part.Body)
				if err != nil {
					return fmt.Errorf("read inline attachment: %w", err)
				}
				if email.InlineImages == nil {
					email.InlineImages = map[string][]byte{}
				}
				email.InlineImages[id] = body
				if filename != "" {
					email.Attachments = append(email.Attachments, Attachment{Filename: filename, Size: int64(len(body))})
				}
				continue
			}
			if filename != "" {
				// Count size without reading full content
				size, err := io.Copy(io.Discard, part.Body)
				if err != nil {
					return fmt.Errorf("failed to read attachment metadata: %w", err)
				}
				email.Attachments = append(email.Attachments, Attachment{
					Filename: filename,
					Size:     size,
				})
			}

		}
	}
	return nil
}

// formatAddress formats an IMAP address into a string
func formatAddress(addr *imap.Address) string {
	if addr.PersonalName != "" {
		return fmt.Sprintf("%s <%s@%s>", addr.PersonalName, addr.MailboxName, addr.HostName)
	}
	return fmt.Sprintf("%s@%s", addr.MailboxName, addr.HostName)
}

// GetUsername returns the authenticated username
func (c *Client) GetUsername() string {
	return c.username
}

// Provider identifies the authenticated mailbox provider.
func (c *Client) Provider() string { return string(c.provider) }

// SaveSent appends the exact SMTP message to the account's Sent mailbox.
func (c *Client) SaveSent(ctx context.Context, raw []byte) error {
	c.mu.Lock()
	defer c.mu.Unlock()
	if err := ctx.Err(); err != nil {
		return err
	}
	folders, err := c.listMailboxes()
	if err != nil {
		return fmt.Errorf("list Sent mailbox: %w", err)
	}
	folder, err := sentFolder(folders)
	if err != nil {
		return err
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	if err := c.client.Append(folder, []string{imap.SeenFlag}, time.Now(), bytes.NewReader(raw)); err != nil {
		return fmt.Errorf("append Sent copy: %w", err)
	}
	return nil
}

func sentFolder(folders []*imap.MailboxInfo) (string, error) {
	var selectable []*imap.MailboxInfo
	for _, folder := range folders {
		noSelect, sent := false, false
		for _, attr := range folder.Attributes {
			noSelect = noSelect || strings.EqualFold(attr, `\Noselect`)
			sent = sent || strings.EqualFold(attr, `\Sent`)
		}
		if noSelect {
			continue
		}
		if sent {
			return folder.Name, nil
		}
		selectable = append(selectable, folder)
	}
	for _, name := range []string{"Sent Messages", "Sent", "Sent Items", "INBOX.Sent Messages", "INBOX.Sent"} {
		for _, folder := range selectable {
			if strings.EqualFold(folder.Name, name) {
				return folder.Name, nil
			}
		}
	}
	return "", fmt.Errorf("sent mailbox not found")
}

// Gmail returns special-use attributes in ordinary LIST responses, including for localized labels.
func (c *Client) gmailSpecialUseFolder(attr string) (string, error) {
	folders, err := c.listMailboxes()
	if err != nil {
		return "", fmt.Errorf("list Gmail mailboxes: %w", err)
	}
	for _, folder := range folders {
		hasAttribute := func(want string) bool {
			return slices.ContainsFunc(folder.Attributes, func(value string) bool { return strings.EqualFold(value, want) })
		}
		if hasAttribute(attr) && !hasAttribute(imap.NoSelectAttr) {
			return folder.Name, nil
		}
	}
	return "", fmt.Errorf("Gmail mailbox with attribute %s not found", attr)
}

func (c *Client) draftFolder() (string, error) {
	if c.provider == mailprovider.Gmail {
		return c.gmailSpecialUseFolder(imap.DraftsAttr)
	}
	folders, err := c.listFolders()
	if err != nil {
		return "", fmt.Errorf("failed to list folders: %w", err)
	}
	for _, name := range []string{"Drafts", "INBOX.Drafts", "[Gmail]/Drafts"} {
		if slices.Contains(folders, name) {
			return name, nil
		}
	}
	return "Drafts", nil
}

// SaveDraft saves an email as a draft in the Drafts folder
func (c *Client) SaveDraft(ctx context.Context, from string, to []string, subject, body string, opts DraftOptions) (string, error) {
	if err := validateDraftHeaders(from, to, subject, opts); err != nil {
		return "", err
	}
	if opts.ReplaceID != "" {
		if _, err := parseUID(opts.ReplaceID); err != nil {
			return "", err
		}
	}
	if err := mailmessage.ValidateAttachments(opts.Attachments); err != nil {
		return "", err
	}

	c.mu.Lock()
	defer c.mu.Unlock()

	draftFolder, err := c.draftFolder()
	if err != nil {
		return "", err
	}
	if opts.ReplaceID != "" && opts.ReplaceValidity != 0 {
		box, err := c.client.Select(draftFolder, false)
		if err != nil {
			return "", err
		}
		if box.UidValidity != opts.ReplaceValidity {
			return "", fmt.Errorf("draft mailbox changed; refresh before replacing")
		}
	}

	// Build email message
	var h message.Header

	// Headers
	h.Set("From", from)
	h.Set("To", strings.Join(to, ", "))

	if len(opts.CC) > 0 {
		h.Set("Cc", strings.Join(opts.CC, ", "))
	}

	if len(opts.BCC) > 0 {
		h.Set("Bcc", strings.Join(opts.BCC, ", "))
	}

	// Handle reply headers if this is a reply draft
	if opts.ReplyToID != "" {
		folder := opts.Folder
		if folder == "" {
			folder = "INBOX"
		}
		if opts.ReplyValidity != 0 {
			box, err := c.client.Select(folder, true)
			if err != nil {
				return "", err
			}
			if box.UidValidity != opts.ReplyValidity {
				return "", fmt.Errorf("reply mailbox changed; refresh before saving")
			}
		}

		originalEmail, err := c.getEmail(folder, opts.ReplyToID)
		if err != nil {
			return "", fmt.Errorf("failed to get original email for reply: %w", err)
		}

		// Build reply subject
		var replySubject string
		if !strings.HasPrefix(strings.ToLower(originalEmail.Subject), "re:") {
			replySubject = "Re: " + originalEmail.Subject
		} else {
			replySubject = originalEmail.Subject
		}
		subject = replySubject

		// Add reply headers
		if originalEmail.MessageID != "" {
			h.Set("In-Reply-To", originalEmail.MessageID)

			// Build References
			refs := originalEmail.References
			if len(refs) == 0 && originalEmail.MessageID != "" {
				refs = []string{originalEmail.MessageID}
			} else if originalEmail.MessageID != "" {
				refs = append(refs, originalEmail.MessageID)
			}
			if len(refs) > 0 {
				h.Set("References", strings.Join(refs, " "))
			}
		}
	}

	h.SetSubject(subject)
	h.SetDate(time.Now())

	// Generate Message-ID
	messageID := fmt.Sprintf("<%s.%s@mcp-icloud-email>", uuid.New().String(), c.username)
	if c.provider == mailprovider.Gmail {
		messageID = fmt.Sprintf("<%s@%s>", uuid.NewString(), c.provider.IMAPHost())
	}
	h.Set("Message-ID", messageID)

	raw, err := mailmessage.Encode(h, body, opts.HTML, opts.Attachments)
	if err != nil {
		return "", err
	}

	// Append to Drafts folder with \Draft flag
	flags := []string{imap.DraftFlag}
	date := time.Now()

	if err := c.client.Append(draftFolder, flags, date, bytes.NewReader(raw)); err != nil {
		return "", fmt.Errorf("failed to append draft: %w", err)
	}

	// Sequence numbers are not UIDs; locate the unique Message-ID we just appended.
	if _, err := c.client.Select(draftFolder, false); err != nil {
		return "", fmt.Errorf("select draft folder after save: %w", err)
	}
	criteria := imap.NewSearchCriteria()
	criteria.Header.Set("Message-ID", messageID)
	uids, err := c.client.UidSearch(criteria)
	if err != nil || len(uids) != 1 {
		return "", fmt.Errorf("draft saved but its UID could not be confirmed: %v", err)
	}
	id := strconv.FormatUint(uint64(uids[0]), 10)
	if opts.ReplaceID != "" && opts.ReplaceID != id {
		previous, _ := parseUID(opts.ReplaceID)
		set := new(imap.SeqSet)
		set.AddNum(previous)
		if err := c.client.UidStore(set, imap.FormatFlagsOp(imap.AddFlags, true), []interface{}{imap.DeletedFlag}, nil); err != nil {
			return id, &DraftSavedError{ID: id, Err: err}
		}
		if err := c.expungeUID(previous); err != nil {
			return id, &DraftSavedError{ID: id, Err: err}
		}
	}
	return id, nil

}

// GetAttachment downloads a specific attachment from an email
func (c *Client) GetAttachment(ctx context.Context, folder, emailID, filename string) (*AttachmentData, error) {
	c.mu.Lock()
	defer c.mu.Unlock()

	// Select the mailbox
	if _, err := c.client.Select(folder, false); err != nil {
		return nil, fmt.Errorf("failed to select folder %s: %w", folder, err)
	}

	// Parse UID
	uid, err := parseUID(emailID)
	if err != nil {
		return nil, err
	}

	// Create sequence set
	seqSet := new(imap.SeqSet)
	seqSet.AddNum(uid)

	// First, fetch BODYSTRUCTURE to find the attachment
	messages := make(chan *imap.Message, 1)
	done := make(chan error, 1)

	go func() {
		done <- c.client.UidFetch(seqSet, []imap.FetchItem{imap.FetchBodyStructure}, messages)
	}()

	msg := <-messages
	if msg == nil {
		if err := <-done; err != nil {
			return nil, fmt.Errorf("failed to fetch email structure: %w", err)
		}
		return nil, fmt.Errorf("email not found")
	}

	if err := <-done; err != nil {
		return nil, fmt.Errorf("failed to fetch email structure: %w", err)
	}

	// Parse BODYSTRUCTURE to find attachment part
	// This is a simplified implementation - for production, you'd need more robust parsing
	// For now, we'll fetch the entire message and parse it

	// Fetch full message body
	messages2 := make(chan *imap.Message, 1)
	done2 := make(chan error, 1)
	section := &imap.BodySectionName{Peek: true, Partial: []int{0, maxMessageSize + 1}}

	go func() {
		done2 <- c.client.UidFetch(seqSet, []imap.FetchItem{section.FetchItem()}, messages2)
	}()

	msg2 := <-messages2
	if msg2 == nil {
		if err := <-done2; err != nil {
			return nil, fmt.Errorf("failed to fetch message body: %w", err)
		}
		return nil, fmt.Errorf("email not found")
	}

	if err := <-done2; err != nil {
		return nil, fmt.Errorf("failed to fetch message body: %w", err)
	}

	// Parse the message
	var bodyLiteral imap.Literal
	for _, literal := range msg2.Body {
		bodyLiteral = literal
		break
	}

	if bodyLiteral == nil {
		return nil, fmt.Errorf("failed to get message body")
	}
	body, err := readBoundedBody(bodyLiteral)
	if err != nil {
		return nil, err
	}

	return findAttachment(body, filename)
}

func findAttachment(rawMessage []byte, filename string) (*AttachmentData, error) {
	mr, err := message.CreateReader(bytes.NewReader(rawMessage))
	if err != nil {
		return nil, fmt.Errorf("failed to create message reader: %w", err)
	}

	// Look for the attachment
	for {
		part, err := mr.NextPart()
		if err == io.EOF {
			break
		}
		if err != nil {
			return nil, fmt.Errorf("failed to read message part: %w", err)
		}

		if h, ok := part.Header.(*message.AttachmentHeader); ok {
			attachFilename, _ := h.Filename()
			if attachFilename == filename {
				// Found the attachment
				content, err := io.ReadAll(part.Body)
				if err != nil {
					return nil, fmt.Errorf("failed to read attachment content: %w", err)
				}

				mimeType, _, _ := h.ContentType()

				return &AttachmentData{
					Filename: attachFilename,
					Content:  content,
					MIMEType: mimeType,
					Size:     int64(len(content)),
				}, nil
			}
		}
	}

	return nil, fmt.Errorf("attachment '%s' not found in email", filename)
}

// FlagEmail sets or removes flags on an email
// Flag colors use the Apple Mail bit mapping standardized in RFC 9979 §3.
var flagColors = []string{"red", "orange", "yellow", "green", "blue", "purple", "gray"}

func flagColor(flags []string) string {
	flagged, bits := false, 0
	for _, flag := range flags {
		if strings.EqualFold(flag, imap.FlaggedFlag) {
			flagged = true
		}
		for i := 0; i < 3; i++ {
			if strings.EqualFold(flag, fmt.Sprintf("$MailFlagBit%d", i)) {
				bits |= 1 << i
			}
		}
	}
	if !flagged {
		return ""
	}
	if bits < len(flagColors) {
		return flagColors[bits]
	}
	return "red"
}

func flagKeywords(kind, color string) ([]interface{}, error) {
	if kind == "none" {
		return nil, nil
	}
	keyword := map[string]string{"follow-up": "$FollowUp", "important": "$Important", "deadline": "$Deadline"}[kind]
	if keyword == "" {
		return nil, fmt.Errorf("invalid flag type: %s", kind)
	}
	flags := []interface{}{imap.FlaggedFlag, keyword}
	if color == "" {
		return flags, nil
	}
	for index, name := range flagColors {
		if color == name {
			for bit := 0; bit < 3; bit++ {
				if index&(1<<bit) != 0 {
					flags = append(flags, fmt.Sprintf("$MailFlagBit%d", bit))
				}
			}
			return flags, nil
		}
	}
	return nil, fmt.Errorf("invalid color: %s", color)
}

func (c *Client) FlagEmail(ctx context.Context, folder, emailID, flagType, color string) error {
	flags, err := flagKeywords(flagType, color)
	if err != nil {
		return err
	}
	uid, err := parseUID(emailID)
	if err != nil {
		return err
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	if _, err := c.client.Select(folder, false); err != nil {
		return fmt.Errorf("select flag folder: %w", err)
	}
	set := new(imap.SeqSet)
	set.AddNum(uid)
	clear := []interface{}{"$MailFlagBit0", "$MailFlagBit1", "$MailFlagBit2", "$FollowUp", "$Important", "$Deadline", "$FlagRed", "$FlagOrange", "$FlagYellow", "$FlagGreen", "$FlagBlue", "$FlagPurple", "$FlagGray"}
	if flagType == "none" {
		clear = append(clear, imap.FlaggedFlag)
	}
	if err := c.client.UidStore(set, imap.FormatFlagsOp(imap.RemoveFlags, true), clear, nil); err != nil {
		return fmt.Errorf("clear previous flag color: %w", err)
	}
	if len(flags) > 0 {
		if err := c.client.UidStore(set, imap.FormatFlagsOp(imap.AddFlags, true), flags, nil); err != nil {
			return fmt.Errorf("set flags: %w", err)
		}
	}
	return nil
}

func validateDraftHeaders(from string, to []string, subject string, opts DraftOptions) error {
	if strings.ContainsAny(subject, "\r\n") {
		return fmt.Errorf("subject contains a line break")
	}
	addresses := append([]string{from}, to...)
	addresses = append(addresses, opts.CC...)
	addresses = append(addresses, opts.BCC...)
	for _, address := range addresses {
		if strings.ContainsAny(address, "\r\n") {
			return fmt.Errorf("address contains a line break")
		}
		if _, err := netmail.ParseAddress(address); err != nil {
			return fmt.Errorf("invalid draft address: %w", err)
		}
	}
	return nil
}

// CreateFolder creates a new mailbox folder
func (c *Client) CreateFolder(ctx context.Context, name, parent string) error {
	c.mu.Lock()
	defer c.mu.Unlock()

	// Construct full folder path
	folderPath := name
	if parent != "" {
		folderPath = parent + "/" + name
	}

	// Create the folder
	if err := c.client.Create(folderPath); err != nil {
		return fmt.Errorf("failed to create folder %s: %w", folderPath, err)
	}

	return nil
}

// DeleteFolder deletes a mailbox folder
func (c *Client) DeleteFolder(ctx context.Context, name string, force bool) (wasEmpty bool, emailCount int, err error) {
	c.mu.Lock()
	defer c.mu.Unlock()

	// Check if folder exists and count emails
	count, countErr := c.countEmails(name, EmailFilters{})
	if countErr != nil {
		// If we can't select the folder, it might not exist
		err = fmt.Errorf("failed to access folder %s: %w", name, countErr)
		return false, 0, err
	}

	// If folder is not empty and force is false, return error
	if count > 0 && !force {
		return false, count, fmt.Errorf("folder %s is not empty (contains %d emails)", name, count)
	}

	// Delete the folder
	if deleteErr := c.client.Delete(name); deleteErr != nil {
		err = fmt.Errorf("failed to delete folder %s: %w", name, deleteErr)
		return false, count, err
	}

	wasEmpty = (count == 0)
	return wasEmpty, count, nil
}
