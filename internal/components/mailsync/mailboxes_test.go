package mailsync

import (
	"context"
	"encoding/base64"
	"testing"
	"time"

	"github.com/olegpustovit/mail/imap"
	"github.com/olegpustovit/mail/internal/mailprovider"
	"github.com/olegpustovit/mail/internal/pg/pgtest"
)

func TestScopedMailboxMonitorAndUnlink(t *testing.T) {
	dsn, schema := pgtest.New(t)
	const owner = "owner@example.com"
	const gmail = owner + "\nother-mailbox"
	key := base64.StdEncoding.EncodeToString(make([]byte, 32))
	s, err := openService(t.Context(), dsn, key, schema, &Service{
		mailboxCredentials: func(_ context.Context, scope string) (mailprovider.Provider, string, string, error) {
			if scope == owner {
				return mailprovider.ICloud, owner, "test-password", nil
			}
			return mailprovider.Gmail, owner, "test-password", nil
		},
		dialMailboxSync: func(_ context.Context, provider mailprovider.Provider, _, _ string, _ func()) (syncTransport, error) {
			return &syncFake{validity: 7, next: 1, names: []string{string(provider)}, closed: make(chan struct{})}, nil
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := s.Close(context.Background()); err != nil {
			t.Error(err)
		}
	})
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	for _, box := range []struct {
		scope    string
		provider mailprovider.Provider
	}{{owner, mailprovider.ICloud}, {gmail, mailprovider.Gmail}} {
		if err := s.WaitReady(ctx, box.scope); err != nil {
			t.Fatal(err)
		}
		folders, err := s.Folders(ctx, box.scope, owner)
		if err != nil || len(folders) != 1 || folders[0].Name != string(box.provider) {
			t.Fatalf("monitor for %s: folders=%v err=%v", box.provider, folders, err)
		}
		prefs := defaultPreferences()
		prefs.Theme = "dark"
		if err := s.SavePreferences(ctx, box.scope, prefs); err != nil {
			t.Fatal(err)
		}
		msg := Metadata{Owner: box.scope, Account: owner, BodyCached: true, Email: imap.Email{
			Folder: folders[0].Name, ID: "42", UIDValidity: 7, Date: time.Now(), BodyPlain: "cached body",
		}}
		msg.Key = messageKey(msg.Owner, msg.Account, msg.Folder, msg.UIDValidity, msg.ID)
		if err := seedMessage(s, msg); err != nil {
			t.Fatal(err)
		}
	}
	if err := s.Invalidate(ctx, gmail, true); err != nil {
		t.Fatal(err)
	}
	for _, check := range []struct {
		scope, theme string
		count        int
	}{{owner, "dark", 1}, {gmail, "system", 0}} {
		prefs, err := s.Preferences(ctx, check.scope)
		if err != nil || prefs.Theme != check.theme {
			t.Fatalf("preferences after unlink: theme=%q err=%v", prefs.Theme, err)
		}
		if count := countMessages(s, "owner = $1 AND body_cached", check.scope); count != check.count {
			t.Fatalf("cached bodies after unlink = %d, want %d", count, check.count)
		}
		status, err := s.Status(ctx, check.scope, owner)
		if err != nil || (status.Phase == "connecting") != (check.count == 0) {
			t.Fatalf("status after unlink: phase=%q err=%v", status.Phase, err)
		}
	}
}
