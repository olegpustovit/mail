package mailmcp

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"math"
	"slices"
	"strings"
	"sync"
	"time"

	"github.com/google/jsonschema-go/jsonschema"
	"github.com/google/uuid"
	"github.com/modelcontextprotocol/go-sdk/mcp"
	"github.com/olegpustovit/mail/imap"
	"github.com/olegpustovit/mail/tools"
)

type field struct {
	name, kind, description string
	required                bool
	defaultValue            any
	minimum, maximum        *float64
	minLength               *int
	enum                    []string
}

type Dependencies struct {
	IMAP      tools.EmailService
	SMTP      tools.EmailSender
	FromEmail string
	Provider  string
	Close     func()
}

type Resolver func(context.Context) (Dependencies, error)

func str(name, description string, required bool, defaultValue any) field {
	return field{name: name, kind: "string", description: description, required: required, defaultValue: defaultValue}
}

func boolean(name, description string, defaultValue any) field {
	return field{name: name, kind: "boolean", description: description, defaultValue: defaultValue}
}

func number(name, description string, defaultValue any, minimum, maximum *float64) field {
	return field{name: name, kind: "number", description: description, defaultValue: defaultValue, minimum: minimum, maximum: maximum}
}

func positiveNumber(name, description string, defaultValue any) field {
	min := float64(1)
	return number(name, description, defaultValue, &min, nil)
}

func nonnegativeNumber(name, description string, defaultValue any) field {
	min := float64(0)
	return number(name, description, defaultValue, &min, nil)
}

func requiredString(name, description string) field {
	min := 1
	f := str(name, description, true, nil)
	f.minLength = &min
	return f
}

func enumString(name, description string, values ...string) field {
	f := str(name, description, false, nil)
	f.enum = values
	return f
}

func addressList(name, description string, required bool) field {
	return field{name: name, kind: "address-list", description: description, required: required}
}

func schema(fields ...field) *jsonschema.Schema {
	properties := make(map[string]*jsonschema.Schema, len(fields))
	var required []string
	for _, f := range fields {
		p := &jsonschema.Schema{Type: f.kind, Description: f.description, MinLength: f.minLength, Minimum: f.minimum, Maximum: f.maximum}
		if f.kind == "address-list" {
			p.Type = ""
			p.OneOf = []*jsonschema.Schema{
				{Type: "string", MinLength: ptrInt(1)},
				{Type: "array", Items: &jsonschema.Schema{Type: "string"}},
			}
		}
		if f.defaultValue != nil {
			p.Default, _ = json.Marshal(f.defaultValue)
		}
		if len(f.enum) > 0 {
			for _, v := range f.enum {
				p.Enum = append(p.Enum, v)
			}
		}
		properties[f.name] = p
		if f.required {
			required = append(required, f.name)
		}
	}
	return &jsonschema.Schema{Type: "object", Properties: properties, Required: required, AdditionalProperties: &jsonschema.Schema{Not: &jsonschema.Schema{}}}
}

func tool(name, description string, readOnly, destructive, idempotent bool, input *jsonschema.Schema) *mcp.Tool {
	return &mcp.Tool{
		Name: name, Description: description, InputSchema: input,
		Annotations: &mcp.ToolAnnotations{ReadOnlyHint: readOnly, DestructiveHint: &destructive, IdempotentHint: idempotent},
	}
}

type MailboxInfo struct {
	Address  string `json:"address"`
	Provider string `json:"provider"`
	Primary  bool   `json:"primary,omitempty"`
}

// AccountResolver selects among the request principal's mailboxes. An empty address selects the default.
type AccountResolver interface {
	ListMailboxes(ctx context.Context) ([]MailboxInfo, error)
	ResolveMailbox(ctx context.Context, mailbox string) (Dependencies, error)
}

var ErrMailboxNotFound = errors.New("mailbox not found; use list_mailboxes to see connected addresses")

type singleAccount struct{ Resolver }

func (r singleAccount) ListMailboxes(ctx context.Context) ([]MailboxInfo, error) {
	d, err := r.ResolveMailbox(ctx, "")
	if err != nil {
		return nil, err
	}
	if d.Close != nil {
		defer d.Close()
	}
	return []MailboxInfo{{Address: d.FromEmail, Provider: d.Provider, Primary: true}}, nil
}

func (r singleAccount) ResolveMailbox(ctx context.Context, address string) (Dependencies, error) {
	d, err := r.Resolver(ctx)
	if err == nil && address != "" && !strings.EqualFold(d.FromEmail, address) {
		if d.Close != nil {
			d.Close()
		}
		return Dependencies{}, ErrMailboxNotFound
	}
	if client, ok := d.IMAP.(*imap.Client); err == nil && ok {
		if d.Provider == "" {
			d.Provider = client.Provider()
		}
		d.IMAP = standaloneMailbox{client}
	}
	return d, err
}

type standaloneMailbox struct{ *imap.Client }

func (m standaloneMailbox) searchFolders(ctx context.Context, name string) ([]string, error) {
	role := strings.ToLower(name)
	all := role == "all" || role == "*"
	switch role {
	case "all", "*", "sent", "drafts", "archive", "trash", "junk":
	default:
		return []string{name}, nil
	}
	folders, err := m.ListFolderInfo(ctx)
	if err != nil {
		return nil, err
	}
	if all {
		names := make([]string, 0, len(folders))
		for _, folder := range folders {
			if folder.Role != "trash" && folder.Role != "junk" {
				names = append(names, folder.Name)
			}
		}
		return names, nil
	}
	for _, match := range []func(imap.FolderInfo) bool{
		func(f imap.FolderInfo) bool { return f.Name == name },
		func(f imap.FolderInfo) bool { return strings.EqualFold(f.Name, name) },
		func(f imap.FolderInfo) bool { return f.Role == role },
	} {
		if i := slices.IndexFunc(folders, match); i >= 0 {
			return []string{folders[i].Name}, nil
		}
	}
	return []string{name}, nil
}

func (m standaloneMailbox) SearchEmails(ctx context.Context, folder, query string, filters imap.EmailFilters) ([]imap.Email, int, error) {
	folders, err := m.searchFolders(ctx, folder)
	if err != nil {
		return nil, 0, err
	}
	return imap.SearchFolderPage(ctx, folders, query, filters, m.Client.SearchEmails)
}

func (m standaloneMailbox) CountEmails(ctx context.Context, folder string, filters imap.EmailFilters) (int, error) {
	folders, err := m.searchFolders(ctx, folder)
	if err != nil {
		return 0, err
	}
	total := 0
	for _, name := range folders {
		count, err := m.Client.CountEmails(ctx, name, filters)
		if err != nil {
			return 0, err
		}
		total += count
	}
	return total, nil
}

// New builds the MCP server for a single account, including standalone stdio.
func New(resolve Resolver, version string) *mcp.Server {
	return NewWithAccounts(singleAccount{resolve}, version)
}

func NewWithAccounts(resolve AccountResolver, version string) *mcp.Server {
	s := mcp.NewServer(&mcp.Implementation{Name: "Terminal Mail Server", Version: version}, nil)
	register := func(t *mcp.Tool, call func(context.Context, *mcp.CallToolRequest, map[string]any) (*mcp.CallToolResult, error)) {
		mcp.AddTool[map[string]any, any](s, t, func(ctx context.Context, req *mcp.CallToolRequest, args map[string]any) (*mcp.CallToolResult, any, error) {
			ctx, cancel := context.WithTimeout(ctx, 60*time.Second)
			defer cancel()
			start := time.Now()
			logger := slog.With("request_id", uuid.NewString(), "tool", req.Params.Name)
			logger.Debug("tool call started")
			result, err := invoke(ctx, req, func(ctx context.Context, req *mcp.CallToolRequest) (*mcp.CallToolResult, error) {
				return call(ctx, req, args)
			})
			switch {
			case err != nil:
				logger.Error("tool call failed", "duration_ms", time.Since(start).Milliseconds(), "error", err)
			case result != nil && result.IsError:
				logger.Warn("tool call returned error", "duration_ms", time.Since(start).Milliseconds())
			default:
				logger.Info("tool call completed", "duration_ms", time.Since(start).Milliseconds())
			}
			return result, nil, err
		})
	}
	add := func(t *mcp.Tool, factory func(Dependencies) mcp.ToolHandler) {
		t.InputSchema.(*jsonschema.Schema).Properties["mailbox"] = &jsonschema.Schema{Type: "string", Description: "Mailbox address from list_mailboxes. Omit to use the primary or first connected mailbox."}
		register(t, func(ctx context.Context, req *mcp.CallToolRequest, args map[string]any) (*mcp.CallToolResult, error) {
			address, _ := args["mailbox"].(string)
			d, err := resolve.ResolveMailbox(ctx, address)
			if err != nil {
				return nil, err
			}
			if d.Close != nil {
				defer d.Close()
			}
			result, err := factory(d)(ctx, req)
			if err != nil || result.IsError {
				return result, err
			}
			// The existing tool handlers return a single JSON object as text.
			var response map[string]json.RawMessage
			if err := json.Unmarshal([]byte(result.Content[0].(*mcp.TextContent).Text), &response); err != nil {
				return nil, err
			}
			response["mailbox"], _ = json.Marshal(d.FromEmail)
			if d.Provider != "" {
				response["provider"], _ = json.Marshal(d.Provider)
			}
			return jsonResult(response)
		})
	}
	register(tool("list_mailboxes", "List connected mailbox addresses and providers.", true, false, true, schema()), func(ctx context.Context, _ *mcp.CallToolRequest, _ map[string]any) (*mcp.CallToolResult, error) {
		boxes, err := resolve.ListMailboxes(ctx)
		if err != nil {
			return nil, err
		}
		if boxes == nil {
			boxes = []MailboxInfo{}
		}
		return jsonResult(map[string]any{"count": len(boxes), "mailboxes": boxes})
	})
	allMailboxes := str("mailbox", "Omit or pass all or * to use all connected mailboxes, or pass an address from list_mailboxes.", false, nil)

	register(tool("search_emails", "Search and list emails with optional filters. Use list_folders first to discover valid folder names. Returns each email's id (use with get_email), from, to, subject, date, and unread status.", true, false, true, schema(
		str("query", "Search term to find in subject and body text", false, nil),
		allMailboxes, str("folder", "Folder name or logical role (inbox, sent, drafts, archive, trash, junk). Use all or * for all folders except trash and junk.", false, "INBOX"),
		positiveNumber("last_days", "Only return emails from the last N days. Ignored if 'since' is provided.", float64(30)),
		number("limit", "Maximum number of emails to return. Most recent emails are returned first.", float64(50), ptrFloat(1), ptrFloat(200)),
		nonnegativeNumber("offset", "Number of most-recent matching emails to skip (for pagination). Use with limit to page through results.", float64(0)),
		boolean("unread_only", "Only return unread (unseen) emails.", false),
		str("since", "Start date filter in RFC 3339 format. Overrides last_days.", false, nil),
		str("before", "End date filter in RFC 3339 format.", false, nil),
	)), searchMailboxes(resolve))
	add(tool("get_email", "Fetch full email content by ID. Use search_emails to find the email ID, folder, and mailbox. Returns full message content and attachment metadata.", true, false, true, schema(
		requiredString("email_id", "Email UID from search_emails results."), str("folder", "Mailbox folder containing the email.", false, "INBOX"),
	)), func(d Dependencies) mcp.ToolHandler { return tools.GetEmailHandler(d.IMAP) })
	add(tool("send_email", "Compose and send a new email via SMTP. Calling twice will send duplicate emails.", false, false, false, schema(
		addressList("to", "Recipient email address (string) or JSON array of addresses.", true), requiredString("subject", "Email subject line."), requiredString("body", "Email body content. Plain text by default; set html=true for HTML."),
		addressList("cc", "CC email address (string) or JSON array of addresses.", false), addressList("bcc", "BCC email address (string) or JSON array of addresses.", false), boolean("html", "Set true if body contains HTML. A plain text version is auto-generated.", false),
	)), func(d Dependencies) mcp.ToolHandler { return tools.SendEmailHandler(d.SMTP, d.FromEmail) })
	add(tool("reply_email", "Reply to an existing email. Automatically sets In-Reply-To/References headers and Re: subject prefix. Calling twice sends duplicate replies.", false, false, false, schema(
		requiredString("email_id", "Email UID of the message being replied to."), requiredString("body", "Reply body content. Plain text by default; set html=true for HTML."), str("folder", "Mailbox folder containing the original email.", false, "INBOX"), boolean("reply_all", "Reply to all original recipients (To + CC) instead of just the sender.", false), boolean("html", "Set true if body contains HTML.", false),
	)), func(d Dependencies) mcp.ToolHandler { return tools.ReplyEmailHandler(d.IMAP, d.SMTP) })
	add(tool("delete_email", "Delete an email. By default moves to trash. Set permanent=true for immediate removal.", false, true, true, schema(
		requiredString("email_id", "Email UID to delete."), str("folder", "Mailbox folder containing the email.", false, "INBOX"), boolean("permanent", "Permanently expunge the email instead of moving to trash. This cannot be undone.", false),
	)), func(d Dependencies) mcp.ToolHandler { return tools.DeleteEmailHandler(d.IMAP) })
	add(tool("move_email", "Move an email from one folder to another.", false, true, true, schema(
		requiredString("email_id", "Email UID to move."), str("from_folder", "Source mailbox folder.", false, "INBOX"), requiredString("to_folder", "Destination mailbox folder."),
	)), func(d Dependencies) mcp.ToolHandler { return tools.MoveEmailHandler(d.IMAP) })
	register(tool("list_folders", "List folders for one or all connected mailboxes.", true, false, true, schema(allMailboxes)), listFolders(resolve))
	add(tool("create_folder", "Create a new mailbox folder. Optionally nest under a parent folder.", false, false, false, schema(
		requiredString("name", "Name of the new folder."), str("parent", "Parent folder path for nesting. Omit for top-level folder.", false, nil),
	)), func(d Dependencies) mcp.ToolHandler { return tools.CreateFolderHandler(d.IMAP) })
	add(tool("delete_folder", "Delete a mailbox folder. Refuses if the folder contains emails unless force=true.", false, true, false, schema(
		requiredString("name", "Folder name to delete."), boolean("force", "Delete even if the folder contains emails. All contained emails will be lost.", false),
	)), func(d Dependencies) mcp.ToolHandler { return tools.DeleteFolderHandler(d.IMAP) })
	add(tool("mark_read", "Mark an email as read (seen) or unread (unseen).", false, false, true, schema(
		requiredString("email_id", "Email UID to mark."), str("folder", "Mailbox folder containing the email.", false, "INBOX"), boolean("read", "true to mark as read, false to mark as unread.", true),
	)), func(d Dependencies) mcp.ToolHandler { return tools.MarkReadHandler(d.IMAP) })
	register(tool("count_emails", "Count emails matching filters without fetching content.", true, false, true, schema(
		allMailboxes, str("folder", "Folder name or logical role. Use all or * for all folders except trash and junk.", false, "INBOX"), positiveNumber("last_days", "Only count emails from the last N days.", nil), boolean("unread_only", "Only count unread (unseen) emails.", false),
	)), countMailboxes(resolve))
	add(tool("draft_email", "Save an email as a draft in the Drafts folder for later review and sending.", false, false, false, schema(
		addressList("to", "Recipient email address (string) or JSON array of addresses.", true), requiredString("subject", "Email subject line."), requiredString("body", "Email body content."), addressList("cc", "CC email address (string) or JSON array of addresses.", false), addressList("bcc", "BCC email address (string) or JSON array of addresses.", false), boolean("html", "Set true if body contains HTML.", false), str("reply_to_id", "Email UID of the original message if creating a reply draft.", false, nil), str("folder", "Folder containing the original email for reply drafts.", false, "INBOX"),
	)), func(d Dependencies) mcp.ToolHandler { return tools.DraftEmailHandler(d.IMAP, d.FromEmail) })
	add(tool("get_attachment", "Download an email attachment by filename. Returns base64-encoded content. Server filesystem paths are unavailable.", true, false, true, schema(
		requiredString("email_id", "Email UID containing the attachment."), requiredString("filename", "Exact filename of the attachment."), str("folder", "Mailbox folder containing the email.", false, "INBOX"), str("save_path", "Unsupported on this server; omit to receive base64-encoded content.", false, nil),
	)), func(d Dependencies) mcp.ToolHandler { return tools.GetAttachmentHandler(d.IMAP) })
	flag := enumString("flag", "Flag type to set. Use 'none' to remove all flags.", "follow-up", "important", "deadline", "none")
	flag.required = true
	add(tool("flag_email", "Set or remove flags on an email.", false, false, true, schema(
		requiredString("email_id", "Email UID to flag."), flag, str("folder", "Mailbox folder containing the email.", false, "INBOX"), enumString("color", "Optional flag color.", "red", "orange", "yellow", "green", "blue", "purple"),
	)), func(d Dependencies) mcp.ToolHandler { return tools.FlagEmailHandler(d.IMAP) })

	return s
}

func invoke(ctx context.Context, req *mcp.CallToolRequest, handler mcp.ToolHandler) (result *mcp.CallToolResult, err error) {
	defer func() {
		if recovered := recover(); recovered != nil {
			slog.Error("tool handler panic", "tool", req.Params.Name, "panic", recovered)
			result = &mcp.CallToolResult{IsError: true, Content: []mcp.Content{&mcp.TextContent{Text: "internal tool error"}}}
			err = nil
		}
	}()
	return handler(ctx, req)
}

func ptrFloat(v float64) *float64 { return &v }

func ptrInt(v int) *int { return &v }

func jsonResult(value any) (*mcp.CallToolResult, error) {
	data, err := json.MarshalIndent(value, "", "  ")
	if err != nil {
		return nil, err
	}
	return &mcp.CallToolResult{Content: []mcp.Content{&mcp.TextContent{Text: string(data)}}}, nil
}

type mailboxResult[T any] struct {
	MailboxInfo
	value T
	err   error
}

func acrossMailboxes[T any](ctx context.Context, resolve AccountResolver, args map[string]any, call func(context.Context, Dependencies, bool) (T, error)) ([]mailboxResult[T], error) {
	address, _ := args["mailbox"].(string)
	boxes := []MailboxInfo{{Address: address}}
	if address == "" || address == "*" || strings.EqualFold(address, "all") {
		if _, legacy := resolve.(singleAccount); legacy {
			// The legacy resolver should open its only connection once per call.
			boxes[0].Address = ""
		} else {
			var err error
			boxes, err = resolve.ListMailboxes(ctx)
			if err != nil {
				return nil, err
			}
		}
	}
	if len(boxes) == 0 {
		return nil, ErrMailboxNotFound
	}
	results := make([]mailboxResult[T], len(boxes))
	var work sync.WaitGroup
	for i, box := range boxes {
		work.Go(func() {
			result := &results[i]
			result.MailboxInfo = box
			defer func() {
				if recovered := recover(); recovered != nil {
					slog.ErrorContext(ctx, "mailbox tool panic", "panic", recovered)
					result.err = errors.New("internal tool error")
				}
			}()
			d, err := resolve.ResolveMailbox(ctx, box.Address)
			if err != nil {
				result.err = err
				return
			}
			if d.Close != nil {
				defer d.Close()
			}
			if d.FromEmail != "" {
				result.Address = d.FromEmail
			}
			if d.Provider != "" {
				result.Provider = d.Provider
			}
			result.value, result.err = call(ctx, d, len(boxes) > 1)
		})
	}
	work.Wait()
	var failures []error
	for _, result := range results {
		if result.err != nil {
			failures = append(failures, result.err)
		}
	}
	if len(failures) == len(results) {
		return nil, errors.Join(failures...)
	}
	return results, nil
}

func searchMailboxes(resolve AccountResolver) func(context.Context, *mcp.CallToolRequest, map[string]any) (*mcp.CallToolResult, error) {
	type matches struct {
		emails []imap.Email
		total  int
	}
	return func(ctx context.Context, _ *mcp.CallToolRequest, args map[string]any) (*mcp.CallToolResult, error) {
		folder, query, filters, err := tools.SearchArguments(args)
		if err != nil {
			return nil, err
		}
		results, err := acrossMailboxes(ctx, resolve, args, func(ctx context.Context, d Dependencies, multiple bool) (matches, error) {
			page := filters
			if _, legacy := resolve.(singleAccount); !legacy {
				page.SortByDate = true
			}
			if multiple {
				page.Limit += min(filters.Offset, math.MaxInt-page.Limit)
				page.Offset = 0
			}
			emails, total, err := d.IMAP.SearchEmails(ctx, folder, query, page)
			if err != nil {
				return matches{}, fmt.Errorf("failed to search emails: %w", err)
			}
			emails = slices.Clone(emails)
			for i := range emails {
				emails[i].Mailbox, emails[i].Provider = d.FromEmail, d.Provider
				if emails[i].Folder == "" {
					emails[i].Folder = folder
				}
			}
			return matches{emails, total}, nil
		})
		if err != nil {
			return nil, err
		}
		emails := []imap.Email{}
		addresses := make([]string, 0, len(results))
		failures := map[string]string{}
		total := 0
		for _, result := range results {
			addresses = append(addresses, result.Address)
			if result.err != nil {
				failures[result.Address] = result.err.Error()
				continue
			}
			emails = append(emails, result.value.emails...)
			total += result.value.total
		}
		if len(results) > 1 {
			slices.SortFunc(emails, imap.CompareEmailDate)
			start := min(filters.Offset, len(emails))
			emails = emails[start : start+min(filters.Limit, len(emails)-start)]
		}
		response := map[string]any{"count": len(emails), "total": total, "emails": emails, "folder": folder, "mailboxes": addresses}
		if len(results) == 1 {
			response["mailbox"] = results[0].Address
			if results[0].Provider != "" {
				response["provider"] = results[0].Provider
			}
		}
		if query != "" {
			response["query"] = query
		}
		if len(failures) > 0 {
			response["errors"] = failures
		}
		return jsonResult(response)
	}
}

type mailboxCount struct {
	Mailbox  string `json:"mailbox"`
	Provider string `json:"provider,omitempty"`
	Count    int    `json:"count"`
	Error    string `json:"error,omitempty"`
}

func countMailboxes(resolve AccountResolver) func(context.Context, *mcp.CallToolRequest, map[string]any) (*mcp.CallToolResult, error) {
	return func(ctx context.Context, _ *mcp.CallToolRequest, args map[string]any) (*mcp.CallToolResult, error) {
		folder, filters, err := tools.CountArguments(args)
		if err != nil {
			return nil, err
		}
		results, err := acrossMailboxes(ctx, resolve, args, func(ctx context.Context, d Dependencies, _ bool) (int, error) {
			return d.IMAP.CountEmails(ctx, folder, filters)
		})
		if err != nil {
			return nil, fmt.Errorf("failed to count emails: %w", err)
		}
		counts := make([]mailboxCount, 0, len(results))
		total := 0
		for _, result := range results {
			count := mailboxCount{Mailbox: result.Address, Provider: result.Provider}
			if result.err != nil {
				count.Error = result.err.Error()
			} else {
				count.Count = result.value
				total += count.Count
			}
			counts = append(counts, count)
		}
		response := map[string]any{"count": total, "folder": folder}
		if len(counts) == 1 {
			response["mailbox"] = counts[0].Mailbox
			if counts[0].Provider != "" {
				response["provider"] = counts[0].Provider
			}
		} else {
			response["by_mailbox"] = counts
		}
		if filters.LastDays > 0 {
			response["last_days"] = filters.LastDays
		}
		if filters.UnreadOnly {
			response["unread_only"] = true
		}
		return jsonResult(response)
	}
}

func listFolders(resolve AccountResolver) func(context.Context, *mcp.CallToolRequest, map[string]any) (*mcp.CallToolResult, error) {
	type mailboxFolders struct {
		mailboxCount
		Folders []string `json:"folders"`
	}
	return func(ctx context.Context, _ *mcp.CallToolRequest, args map[string]any) (*mcp.CallToolResult, error) {
		results, err := acrossMailboxes(ctx, resolve, args, func(ctx context.Context, d Dependencies, _ bool) ([]string, error) {
			return d.IMAP.ListFolders(ctx)
		})
		if err != nil {
			return nil, fmt.Errorf("failed to list folders: %w", err)
		}
		boxes := make([]mailboxFolders, 0, len(results))
		primary := 0
		for i, result := range results {
			box := mailboxFolders{mailboxCount: mailboxCount{Mailbox: result.Address, Provider: result.Provider}, Folders: []string{}}
			if result.err != nil {
				box.Error = result.err.Error()
			} else {
				box.Folders = append(box.Folders, result.value...)
				box.Count = len(box.Folders)
			}
			if result.Primary {
				primary = i
			}
			boxes = append(boxes, box)
		}
		response := struct {
			mailboxFolders
			Mailboxes []mailboxFolders `json:"mailboxes,omitempty"`
		}{mailboxFolders: boxes[primary]}
		if len(boxes) > 1 {
			response.Mailboxes = boxes
		}
		return jsonResult(response)
	}
}
