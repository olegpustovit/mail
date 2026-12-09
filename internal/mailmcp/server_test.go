package mailmcp

import (
	"context"
	"encoding/json"
	"errors"
	"math"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/modelcontextprotocol/go-sdk/mcp"
	"github.com/olegpustovit/mail/imap"
	"github.com/olegpustovit/mail/smtp"
	"github.com/olegpustovit/mail/tools"
)

type imapStub struct{ tools.EmailService }

func (imapStub) ListFolders(context.Context) ([]string, error) { return []string{"INBOX"}, nil }

type smtpStub struct {
	tools.EmailSender
	sends int
}

func (s *smtpStub) SendEmail(context.Context, string, []string, string, string, smtp.SendOptions) error {
	s.sends++
	return nil
}

func TestNewRegistersToolsAndResolvesPerCall(t *testing.T) {
	ctx := context.Background()
	resolved, closed := 0, 0
	sender := &smtpStub{}
	s := New(func(context.Context) (Dependencies, error) {
		resolved++
		return Dependencies{IMAP: imapStub{}, SMTP: sender, FromEmail: "owner@icloud.com", Close: func() { closed++ }}, nil
	}, "test")
	if resolved != 0 {
		t.Fatal("server construction must not resolve request credentials")
	}
	c := mcp.NewClient(&mcp.Implementation{Name: "test-client", Version: "test"}, nil)
	clientTransport, serverTransport := mcp.NewInMemoryTransports()
	if _, err := s.Connect(ctx, serverTransport, nil); err != nil {
		t.Fatal(err)
	}
	cs, err := c.Connect(ctx, clientTransport, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer cs.Close()

	listed, err := cs.ListTools(ctx, nil)
	if err != nil {
		t.Fatal(err)
	}
	if len(listed.Tools) != 15 {
		t.Fatalf("listed %d tools, want 15", len(listed.Tools))
	}
	if resolved != 0 {
		t.Fatal("tool discovery must not resolve request credentials")
	}
	invalid, err := cs.CallTool(ctx, &mcp.CallToolParams{Name: "send_email", Arguments: map[string]any{
		"to": "person@example.com", "subject": "hello", "body": "body", "unexpected": true,
	}})
	if err != nil {
		t.Fatal(err)
	}
	if !invalid.IsError || resolved != 0 {
		t.Fatal("invalid tool input must be rejected before resolving account credentials")
	}
	malformed, err := cs.CallTool(ctx, &mcp.CallToolParams{Name: "send_email", Arguments: map[string]any{
		"to": []any{12}, "subject": "hello", "body": "body",
	}})
	if err != nil {
		t.Fatal(err)
	}
	if !malformed.IsError || resolved != 0 {
		t.Fatal("malformed recipient array must be rejected before resolving credentials")
	}
	arraySend, err := cs.CallTool(ctx, &mcp.CallToolParams{Name: "send_email", Arguments: map[string]any{
		"to": []string{"person@example.com"}, "cc": []string{"copy@example.com"}, "bcc": []string{"blind@example.com"}, "subject": "hello", "body": "body",
	}})
	if err != nil || arraySend.IsError || sender.sends != 1 {
		t.Fatalf("address array send result=%+v err=%v sends=%d", arraySend, err, sender.sends)
	}
	result, err := cs.CallTool(ctx, &mcp.CallToolParams{Name: "list_folders"})
	if err != nil {
		t.Fatal(err)
	}
	if result.IsError {
		t.Fatalf("list_folders returned tool error: %+v", result.Content)
	}
	if resolved != 2 || closed != 2 {
		t.Fatalf("resolve/close counts = %d/%d, want 2/2", resolved, closed)
	}
}

type accountStub struct {
	boxes []MailboxInfo
	open  func(string) (Dependencies, error)
}

func (s accountStub) ListMailboxes(context.Context) ([]MailboxInfo, error) { return s.boxes, nil }
func (s accountStub) ResolveMailbox(_ context.Context, address string) (Dependencies, error) {
	return s.open(address)
}

type searchStub struct {
	tools.EmailService
	search  func(context.Context, string, string, imap.EmailFilters) ([]imap.Email, int, error)
	folders []string
	count   int
}

func (s searchStub) SearchEmails(ctx context.Context, folder, query string, filters imap.EmailFilters) ([]imap.Email, int, error) {
	return s.search(ctx, folder, query, filters)
}
func (s searchStub) ListFolders(context.Context) ([]string, error) { return s.folders, nil }
func (s searchStub) CountEmails(context.Context, string, imap.EmailFilters) (int, error) {
	return s.count, nil
}
func (s searchStub) GetEmail(_ context.Context, folder, id string) (*imap.Email, error) {
	return &imap.Email{ID: id, Folder: folder}, nil
}

func TestAccountTools(t *testing.T) {
	const primary, gmail, offline = "p@icloud.test", "g@gmail.test", "off@icloud.test"
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	started := make(chan string, 2)
	release := make(chan struct{})
	closed := make(chan string, 16)
	date := time.Date(2026, 12, 1, 0, 0, 0, 0, time.UTC)
	resolve := accountStub{
		boxes: []MailboxInfo{{Address: gmail, Provider: "gmail"}, {Address: primary, Provider: "icloud", Primary: true}, {Address: offline, Provider: "icloud"}},
		open: func(address string) (Dependencies, error) {
			switch strings.ToLower(address) {
			case offline:
				return Dependencies{}, errors.New("connection revoked")
			case gmail:
				address = gmail
			case "", primary:
				address = primary
			default:
				return Dependencies{}, ErrMailboxNotFound
			}
			provider, folder, count := "icloud", "Sent Messages", 7
			if address == gmail {
				provider, folder, count = "gmail", "[Gmail]/Sent Mail", 5
			}
			service := searchStub{folders: []string{folder}, count: count, search: func(ctx context.Context, folder, query string, page imap.EmailFilters) ([]imap.Email, int, error) {
				if folder != "all" || (query != "test query" && query != "large offset") || !page.UnreadOnly || !page.SortByDate || page.Offset != 0 {
					return nil, 0, errors.New("incorrect search forwarded")
				}
				if query == "test query" {
					if page.Limit != 3 || page.Since == nil || page.LastDays != 0 {
						return nil, 0, errors.New("incorrect merged page or dates")
					}
					started <- address
					select {
					case <-release:
					case <-ctx.Done():
						return nil, 0, ctx.Err()
					}
				} else if page.Limit != math.MaxInt {
					return nil, 0, errors.New("offset plus limit overflowed")
				}
				if address == primary {
					return []imap.Email{{ID: "9", Date: date.Add(time.Hour), Folder: "Archive"}, {ID: "2", Date: date, Folder: "INBOX"}}, count, nil
				}
				return []imap.Email{{ID: "8", Date: date, Folder: "INBOX"}, {ID: "1", Date: date, Folder: "INBOX"}}, count, nil
			}}
			return Dependencies{IMAP: service, FromEmail: address, Provider: provider, Close: func() { closed <- address }}, nil
		},
	}
	client := mcp.NewClient(&mcp.Implementation{Name: "test"}, nil)
	clientTransport, serverTransport := mcp.NewInMemoryTransports()
	if _, err := NewWithAccounts(resolve, "test").Connect(ctx, serverTransport, nil); err != nil {
		t.Fatal(err)
	}
	cs, err := client.Connect(ctx, clientTransport, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer cs.Close()
	call := func(name string, args map[string]any) string {
		t.Helper()
		result, err := cs.CallTool(ctx, &mcp.CallToolParams{Name: name, Arguments: args})
		if err != nil || result.IsError {
			t.Fatalf("%s result=%+v err=%v", name, result, err)
		}
		return result.Content[0].(*mcp.TextContent).Text
	}
	decode := func(raw string, target any) {
		t.Helper()
		if err := json.Unmarshal([]byte(raw), target); err != nil {
			t.Fatalf("decode %s: %v", raw, err)
		}
	}
	var accounts struct {
		Count     int
		Mailboxes []MailboxInfo
	}
	decode(call("list_mailboxes", nil), &accounts)
	if accounts.Count != 3 || !slices.Equal(accounts.Mailboxes, resolve.boxes) || len(closed) != 0 {
		t.Fatalf("listed %+v with %d mailbox connections", accounts, len(closed))
	}

	searchDone := make(chan *mcp.CallToolResult, 1)
	go func() {
		result, err := cs.CallTool(ctx, &mcp.CallToolParams{Name: "search_emails", Arguments: map[string]any{
			"folder": "all", "query": "test query", "offset": 1, "limit": 2, "unread_only": true, "since": "2026-12-01T00:00:00Z",
		}})
		if err != nil {
			t.Error(err)
		}
		searchDone <- result
	}()
	for range 2 {
		select {
		case <-started:
		case <-ctx.Done():
			t.Fatal("mailbox searches did not start in parallel")
		}
	}
	close(release)
	var page struct {
		Count, Total  int
		Folder, Query string
		Emails        []imap.Email
		Mailboxes     []string
		Errors        map[string]string
	}
	select {
	case result := <-searchDone:
		if result == nil || result.IsError {
			t.Fatalf("search failed: %+v", result)
		}
		decode(result.Content[0].(*mcp.TextContent).Text, &page)
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	if page.Count != 2 || page.Total != 12 || len(page.Emails) != 2 || page.Folder != "all" || page.Query != "test query" || !slices.Equal(page.Mailboxes, []string{gmail, primary, offline}) || page.Errors[offline] != "connection revoked" {
		t.Fatalf("unexpected merged page: %+v", page)
	}
	for i, id := range []string{"1", "8"} {
		if email := page.Emails[i]; email.ID != id || email.Mailbox != gmail || email.Provider != "gmail" || email.Folder != "INBOX" {
			t.Fatalf("unexpected tagged email: %+v", email)
		}
	}
	decode(call("search_emails", map[string]any{"mailbox": "*", "folder": "all", "query": "large offset", "offset": 1e30, "unread_only": true}), &page)
	if len(page.Emails) != 0 || page.Count != 0 || page.Total != 12 {
		t.Fatalf("unexpected large offset page: %+v", page)
	}

	var message imap.Email
	decode(call("get_email", map[string]any{"mailbox": strings.ToUpper(gmail), "email_id": "8"}), &message)
	if message.ID != "8" || message.Mailbox != gmail || message.Provider != "gmail" {
		t.Fatalf("unexpected message: %+v", message)
	}
	decode(call("get_email", map[string]any{"email_id": "9"}), &message)
	if message.Mailbox != primary || message.Provider != "icloud" {
		t.Fatalf("unexpected default mailbox: %+v", message)
	}

	var count struct {
		Count     int
		ByMailbox []mailboxCount `json:"by_mailbox"`
	}
	decode(call("count_emails", map[string]any{"mailbox": "ALL", "folder": "*"}), &count)
	if count.Count != 12 || len(count.ByMailbox) != 3 || count.ByMailbox[0].Count != 5 || count.ByMailbox[2].Error != "connection revoked" {
		t.Fatalf("unexpected count: %+v", count)
	}
	var single struct {
		mailboxCount
		LastDays   int  `json:"last_days"`
		UnreadOnly bool `json:"unread_only"`
	}
	decode(call("count_emails", map[string]any{"mailbox": gmail, "last_days": 2, "unread_only": true}), &single)
	if single.Count != 5 || single.Mailbox != gmail || single.Provider != "gmail" || single.LastDays != 2 || !single.UnreadOnly {
		t.Fatalf("unexpected explicit count: %+v", single)
	}
	var folders struct {
		mailboxCount
		Folders   []string
		Mailboxes []struct {
			mailboxCount
			Folders []string
		}
	}
	decode(call("list_folders", nil), &folders)
	if folders.Mailbox != primary || folders.Count != 1 || !slices.Equal(folders.Folders, []string{"Sent Messages"}) || len(folders.Mailboxes) != 3 || folders.Mailboxes[0].Mailbox != gmail || folders.Mailboxes[2].Error != "connection revoked" {
		t.Fatalf("unexpected folders: %+v", folders)
	}
	folders.Mailboxes = nil
	decode(call("list_folders", map[string]any{"mailbox": gmail}), &folders)
	if folders.Mailbox != gmail || folders.Provider != "gmail" || len(folders.Mailboxes) != 0 || !slices.Equal(folders.Folders, []string{"[Gmail]/Sent Mail"}) {
		t.Fatalf("unexpected explicit folders: %+v", folders)
	}
	for _, tc := range []struct {
		name string
		args map[string]any
		want string
	}{
		{"get_email", map[string]any{"mailbox": "missing@example.test", "email_id": "1"}, "list_mailboxes"},
		{"search_emails", map[string]any{"mailbox": offline}, "connection revoked"},
		{"search_emails", map[string]any{"folder": "missing"}, "failed to search emails"},
		{"list_mailboxes", map[string]any{"mailbox": gmail}, "mailbox"},
	} {
		result, err := cs.CallTool(ctx, &mcp.CallToolParams{Name: tc.name, Arguments: tc.args})
		if err != nil || !result.IsError || !strings.Contains(result.Content[0].(*mcp.TextContent).Text, tc.want) {
			t.Fatalf("%s result=%+v err=%v, want tool error containing %q", tc.name, result, err, tc.want)
		}
	}
	if len(closed) != 14 {
		t.Fatalf("closed %d mailbox connections, want 14", len(closed))
	}
}
