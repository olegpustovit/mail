package authhttp

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/olegpustovit/mail/internal/components/auth"
	"github.com/olegpustovit/mail/internal/mailprovider"
)

func TestLinkGmailMailboxesAlongsideLegacyAccount(t *testing.T) {
	s := testService(t)
	ctx := t.Context()
	const owner = "browser-test@olegpustovit.com"
	const legacy = "legacy@example.test"
	const first = "first@gmail.example"
	const second = "second@workspace.example"
	const password = "abcd efgh ijkl mnop"
	if err := s.SaveAccount(ctx, owner, legacy, "synthetic-legacy-password"); err != nil {
		t.Fatal(err)
	}
	h := New(s)
	var changedScope string
	h.ValidateMailbox = func(_ context.Context, _ string, provider mailprovider.Provider, address, got string) error {
		if provider != mailprovider.Gmail || got != "abcdefghijklmnop" {
			t.Fatal("expected Gmail with normalized synthetic input")
		}
		if address == "rejected@example.test" {
			return errors.New("test authentication error")
		}
		return nil
	}
	h.InvalidateAccount = func(ctx context.Context, scope string, disconnect bool) error {
		changedScope = scope
		_, _, _, err := s.MailboxCredentials(ctx, scope)
		if disconnect && !errors.Is(err, auth.ErrMailboxNotFound) {
			t.Fatal("expected Gmail credentials to be removed before sync invalidation")
		}
		if !disconnect && err != nil {
			t.Fatal("expected credentials to be saved before sync invalidation")
		}
		return nil
	}
	request := mailboxRequests(t, s, h, owner)
	link := func(email, provider, current, generation string, status int) {
		t.Helper()
		input, err := json.Marshal(map[string]string{"email": email, "provider": provider, "password": password})
		if err != nil {
			t.Fatal(err)
		}
		request(http.MethodPost, "/api/accounts", current, generation, string(input), status)
	}
	link("rejected@example.test", "gmail", "", "", 400)
	link(legacy, "gmail", "", "", 409)
	link(strings.ToUpper(first), "gmail", "", "", 204)
	firstScope := changedScope
	link(second, "gmail", "", "", 204)
	secondScope := changedScope
	if firstScope == secondScope || auth.MailboxOwner(firstScope) != owner || auth.MailboxOwner(secondScope) != owner {
		t.Fatal("links did not receive independent owner scopes")
	}
	link(first, "gmail", "", "", 409)
	link(first, "gmail", first, "wrong-generation", 404)
	link(first, "gmail", first, auth.MailboxID(firstScope), 204)
	if changedScope != firstScope {
		t.Fatal("replacing a password changed the mailbox scope")
	}
	w := request(http.MethodGet, "/api/me", second, "", "", 200)
	var result struct {
		ICloudEmail string         `json:"icloud_email"`
		Mailbox     auth.Mailbox   `json:"mailbox"`
		Mailboxes   []auth.Mailbox `json:"mailboxes"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &result); err != nil {
		t.Fatal(err)
	}
	if result.ICloudEmail != legacy || result.Mailbox.Address != second || result.Mailbox.ID != auth.MailboxID(secondScope) || len(result.Mailboxes) != 3 || strings.Contains(w.Body.String(), "abcdefghijklmnop") {
		t.Fatal("profile returned incorrect selections or exposed a password")
	}
	request(http.MethodDelete, "/api/accounts", first, "wrong-generation", "", 404)
	request(http.MethodDelete, "/api/accounts", first, auth.MailboxID(firstScope), "", 204)
	link(first, "gmail", "", "", 204)
	if changedScope == firstScope {
		t.Fatal("a new link reused the unlinked mailbox scope")
	}
	for scope, want := range map[string]string{secondScope: second, owner: legacy} {
		_, address, _, err := s.MailboxCredentials(ctx, scope)
		if err != nil || address != want {
			t.Fatal("unrelated mailbox was affected by relinking")
		}
	}
}

func mailboxRequests(t *testing.T, s *auth.Service, h *Handler, owner string) func(string, string, string, string, string, int) *httptest.ResponseRecorder {
	t.Helper()
	ctx := t.Context()
	session := auth.Random()
	if err := s.Put(ctx, auth.Record{ID: auth.Hash(session), Kind: "session", Email: owner, Expires: time.Now().Add(time.Minute)}); err != nil {
		t.Fatal(err)
	}
	mux := http.NewServeMux()
	h.Register(mux)
	request := func(method, path, address, id, body string, status int) *httptest.ResponseRecorder {
		t.Helper()
		r := httptest.NewRequest(method, path, strings.NewReader(body))
		r.AddCookie(&http.Cookie{Name: sessionCookie, Value: session})
		r.Header.Set("Origin", s.Config.BaseURL)
		r.Header.Set("X-Mail-Owner", owner)
		r.Header.Set("X-Mail-Account", address)
		r.Header.Set("X-Mail-Mailbox", id)
		w := httptest.NewRecorder()
		mux.ServeHTTP(w, r)
		if w.Code != status {
			t.Fatalf("%s %s got %d, want %d: %s", method, path, w.Code, status, w.Body)
		}
		return w
	}
	return request
}

func TestFirstICloudLinkUsesPrimaryMCPScope(t *testing.T) {
	s := testService(t)
	h := New(s)
	const owner = "first-icloud@olegpustovit.com"
	const primary = "primary@icloud.example"
	const additional = "secondary@icloud.example"
	const gmail = "gmail@workspace.example"
	h.ValidateMailbox = func(context.Context, string, mailprovider.Provider, string, string) error { return nil }
	request := mailboxRequests(t, s, h, owner)
	link := func(email, provider, current, generation string) auth.Mailbox {
		t.Helper()
		input, err := json.Marshal(map[string]string{"email": email, "provider": provider, "password": "syntheticfixture"})
		if err != nil {
			t.Fatal(err)
		}
		request(http.MethodPost, "/api/accounts", current, generation, string(input), 204)
		mailbox, err := s.Mailbox(t.Context(), owner, email)
		if err != nil {
			t.Fatal(err)
		}
		return mailbox
	}
	assertMCP := func(want string) {
		t.Helper()
		provider, address, _, err := s.MailboxCredentials(t.Context(), owner)
		if want == "" {
			if err == nil {
				t.Fatal("MCP fell through to another mailbox")
			}
			return
		}
		if err != nil || provider != mailprovider.ICloud || address != want {
			t.Fatalf("MCP did not resolve the primary iCloud mailbox: %v", err)
		}
	}
	assertScoped := func(box auth.Mailbox) {
		t.Helper()
		if box.Scope == owner || box.ID == "" || auth.MailboxOwner(box.Scope) != owner {
			t.Fatal("expected a separate browser mailbox scope")
		}
	}
	assertScoped(link(gmail, "gmail", "", ""))
	assertMCP("")
	box := link(primary, "icloud", "", "")
	if box.Scope != owner || box.ID == "" {
		t.Fatal("first iCloud link did not preserve the MCP scope with a browser generation")
	}
	assertMCP(primary)
	if replacement := link(primary, "icloud", primary, box.ID); replacement.ID != box.ID {
		t.Fatal("replacing the primary password changed its browser generation")
	}
	extra := link(additional, "icloud", "", "")
	assertScoped(extra)
	assertMCP(primary)
	request(http.MethodDelete, "/api/accounts", primary, box.ID, "", 204)
	assertMCP("")
	request(http.MethodDelete, "/api/accounts", additional, extra.ID, "", 204)
	relinked := link(primary, "icloud", "", "")
	if relinked.Scope != owner || relinked.ID == "" || relinked.ID == box.ID {
		t.Fatal("reattaching the primary mailbox did not issue a fresh browser generation")
	}
	request(http.MethodDelete, "/api/accounts", primary, box.ID, "", 404)
	assertMCP(primary)
}
