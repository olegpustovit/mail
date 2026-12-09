package mailsync

import (
	"context"
	"slices"
	"testing"
	"time"

	"github.com/olegpustovit/mail/internal/mailprovider"
)

type laneTestClient struct{ commandClient }

func (laneTestClient) Closed() bool                                  { return false }
func (laneTestClient) Close() error                                  { return nil }
func (laneTestClient) ListFolders(context.Context) ([]string, error) { return []string{"INBOX"}, nil }

func TestMailboxCommandProviderAndScope(t *testing.T) {
	ctx := t.Context()
	const owner = "owner@example.com"
	const scoped = owner + "\nother-mailbox"
	provider := mailprovider.Gmail
	s := &Service{
		ctx:      ctx,
		sessions: map[string]map[commandLane]*session{},
		mailboxCredentials: func(_ context.Context, scope string) (mailprovider.Provider, string, string, error) {
			if scope == owner {
				return mailprovider.ICloud, owner, "password", nil
			}
			return provider, owner, "password", nil
		},
	}
	var dialed []mailprovider.Provider
	s.dialMailboxCommand = func(_ context.Context, provider mailprovider.Provider, address, _ string) (*Connection, error) {
		dialed = append(dialed, provider)
		return &Connection{Mail: laneTestClient{}, Address: address}, nil
	}
	legacy, releaseLegacy, err := s.Acquire(ctx, owner)
	if err != nil {
		t.Fatal(err)
	}
	defer releaseLegacy()
	read, stop := context.WithTimeout(ctx, time.Second)
	defer stop()
	gmail, release, err := s.Acquire(read, scoped)
	if err != nil {
		t.Fatal(err)
	}
	release()
	if legacy == gmail {
		t.Fatal("mailboxes shared a command connection")
	}
	provider = mailprovider.ICloud
	replaced, release, err := s.Acquire(ctx, scoped)
	if err != nil {
		t.Fatal(err)
	}
	release()
	if replaced == gmail {
		t.Fatal("command connection survived a provider change")
	}
	if err := s.ValidateMailbox(ctx, scoped, mailprovider.Gmail, owner, "other-password"); err != nil {
		t.Fatal(err)
	}
	want := []mailprovider.Provider{mailprovider.ICloud, mailprovider.Gmail, mailprovider.ICloud, mailprovider.Gmail}
	if !slices.Equal(dialed, want) {
		t.Fatalf("dialed %v, want %v", dialed, want)
	}
}

func TestBulkAndInteractiveCommandLanesDoNotBlockEachOther(t *testing.T) {
	ctx := context.Background()
	s := &Service{ctx: ctx, sessions: map[string]map[commandLane]*session{}, credentials: func(context.Context, string) (string, string, error) { return "owner@example.com", "password", nil }}
	s.dialCommand = func(context.Context, string, string) (*Connection, error) {
		return &Connection{Mail: laneTestClient{}}, nil
	}
	bulk, releaseBulk, err := s.AcquireBulk(ctx, "owner")
	if err != nil {
		t.Fatal(err)
	}
	defer releaseBulk()
	interactive, releaseInteractive, err := s.Acquire(ctx, "owner")
	if err != nil {
		t.Fatal(err)
	}
	defer releaseInteractive()
	if bulk == interactive {
		t.Fatal("bulk and interactive work shared one command connection")
	}
}

func TestBrowserPrefetchDoesNotBlockOpeningMail(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	s := &Service{ctx: ctx, sessions: map[string]map[commandLane]*session{}, credentials: func(context.Context, string) (string, string, error) { return "owner@example.com", "password", nil }}
	s.dialCommand = func(context.Context, string, string) (*Connection, error) {
		return &Connection{Mail: laneTestClient{}}, nil
	}
	background, releaseBackground, err := s.acquireForActor(ctx, "owner", "prefetch:web:session")
	if err != nil {
		t.Fatal(err)
	}
	defer releaseBackground()
	foreground, releaseForeground, err := s.acquireForActor(ctx, "owner", "web:session")
	if err != nil {
		t.Fatal(err)
	}
	defer releaseForeground()
	if background == foreground {
		t.Fatal("opening mail shared the prefetch connection")
	}
}
