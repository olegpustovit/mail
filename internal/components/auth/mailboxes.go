package auth

import (
	"context"
	"crypto/rand"
	"errors"
	"strings"

	"github.com/olegpustovit/mail/internal/mailprovider"
	"github.com/olegpustovit/mail/internal/pg"
)

var ErrMailboxNotFound = errors.New("mailbox not found")
var ErrPrimaryAccountExists = errors.New("primary iCloud account is already linked")
var ErrMailboxProvider = errors.New("mailbox is already linked with a different provider")

type Mailbox struct {
	Address  string                `json:"address"`
	Provider mailprovider.Provider `json:"provider"`
	ID       string                `json:"id,omitempty"`
	Scope    string                `json:"-"`
}

// MailboxOwner returns the Microapps ID email associated with a sync scope.
// Legacy mailboxes use that email directly, preserving their mirror and MCP binding.
func MailboxOwner(scope string) string {
	owner, _, _ := strings.Cut(scope, "\n")
	return owner
}

// MailboxID distinguishes separate links to the same address for browser replicas.
func MailboxID(scope string) string {
	_, id, _ := strings.Cut(scope, "\n")
	return id
}

const mailboxesQuery = `SELECT icloud_email AS address, 'icloud' AS provider, email AS scope, mailbox_id, 0 AS priority
	FROM accounts WHERE email = $1 AND secret IS NOT NULL AND length(secret) > 0
	UNION ALL
	SELECT address, provider, scope, '', 1 FROM linked_mailboxes WHERE owner = $1`

func (s *Service) Mailboxes(ctx context.Context, owner string) ([]Mailbox, error) {
	rows, err := s.pool.Query(ctx, "SELECT address, provider, scope, mailbox_id FROM ("+mailboxesQuery+") boxes ORDER BY priority, address", owner)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	boxes := []Mailbox{}
	for rows.Next() {
		var box Mailbox
		if err := rows.Scan(&box.Address, &box.Provider, &box.Scope, &box.ID); err != nil {
			return nil, err
		}
		if box.Scope != owner {
			box.ID = MailboxID(box.Scope)
		}
		boxes = append(boxes, box)
	}
	return boxes, rows.Err()
}

func (s *Service) Mailbox(ctx context.Context, owner, address string) (Mailbox, error) {
	var box Mailbox
	err := s.pool.QueryRow(ctx, "SELECT address, provider, scope, mailbox_id FROM ("+mailboxesQuery+") boxes WHERE address = $2 ORDER BY priority LIMIT 1", owner, address).Scan(&box.Address, &box.Provider, &box.Scope, &box.ID)
	if errors.Is(err, pg.ErrNoRows) {
		err = ErrMailboxNotFound
	}
	if box.Scope != owner {
		box.ID = MailboxID(box.Scope)
	}
	return box, err
}

func mailboxAAD(owner, address string, provider mailprovider.Provider) []byte {
	return []byte("mailbox\n" + owner + "\n" + address + "\n" + string(provider))
}

func (s *Service) SaveMailbox(ctx context.Context, owner, address string, provider mailprovider.Provider, password string) (string, error) {
	nonce := make([]byte, s.cipher.NonceSize())
	if _, err := rand.Read(nonce); err != nil {
		return "", err
	}
	secret := s.cipher.Seal(nonce, nonce, []byte(password), mailboxAAD(owner, address, provider))
	var scope string
	err := s.pool.QueryRow(ctx, `INSERT INTO linked_mailboxes (owner, address, provider, scope, secret)
		VALUES ($1, $2, $3, $4, $5) ON CONFLICT (owner, address) DO UPDATE SET secret = EXCLUDED.secret
		WHERE linked_mailboxes.provider = EXCLUDED.provider RETURNING scope`,
		owner, address, provider, owner+"\n"+Random(), secret).Scan(&scope)
	if errors.Is(err, pg.ErrNoRows) {
		err = ErrMailboxProvider
	}
	return scope, err
}

func (s *Service) DeleteMailbox(ctx context.Context, owner string, box Mailbox) error {
	if box.Scope == owner {
		result, err := s.pool.Exec(ctx, "DELETE FROM accounts WHERE email = $1 AND icloud_email = $2 AND mailbox_id = $3", owner, box.Address, box.ID)
		if err == nil && result.RowsAffected() == 0 {
			return ErrMailboxNotFound
		}
		return err
	}
	_, err := s.pool.Exec(ctx, "DELETE FROM linked_mailboxes WHERE owner = $1 AND scope = $2", owner, box.Scope)
	return err
}

func (s *Service) MailboxCredentials(ctx context.Context, scope string) (mailprovider.Provider, string, string, error) {
	owner := MailboxOwner(scope)
	if scope == owner {
		address, password, err := s.Credentials(ctx, owner)
		return mailprovider.ICloud, address, password, err
	}
	if err := s.CheckOwner(ctx, owner, false); err != nil {
		return "", "", "", err
	}
	var provider mailprovider.Provider
	var address string
	var secret []byte
	err := s.pool.QueryRow(ctx, "SELECT provider, address, secret FROM linked_mailboxes WHERE scope = $1 AND owner = $2", scope, owner).Scan(&provider, &address, &secret)
	if errors.Is(err, pg.ErrNoRows) {
		return "", "", "", ErrMailboxNotFound
	}
	if err != nil {
		return "", "", "", err
	}
	n := s.cipher.NonceSize()
	if len(secret) < n {
		return "", "", "", errors.New("invalid encrypted mailbox password")
	}
	password, err := s.cipher.Open(nil, secret[:n], secret[n:], mailboxAAD(owner, address, provider))
	return provider, address, string(password), err
}
