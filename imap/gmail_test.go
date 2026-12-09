package imap

import (
	"bufio"
	"errors"
	"fmt"
	"io"
	"net"
	"strings"
	"testing"
	"time"

	"github.com/emersion/go-imap"
	"github.com/olegpustovit/mail/internal/mailprovider"
)

const gmailFixtureAddress = "person@example.test"
const gmailFixturePassword = "synthetic-app-password"

func TestGmailCommandDiscoversLocalizedSpecialUseMailboxes(t *testing.T) {
	c, err := newClientConnection(t.Context(), gmailFixture(t), mailprovider.Gmail, gmailFixtureAddress, gmailFixturePassword)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	if got, err := c.draftFolder(); err != nil || got != "[Gmail]/Entwuerfe" {
		t.Fatalf("drafts folder = %q, %v", got, err)
	}
	if got, err := c.gmailSpecialUseFolder(imap.TrashAttr); err != nil || got != "[Gmail]/Papierkorb" {
		t.Fatalf("trash folder = %q, %v", got, err)
	}
	if _, err := c.gmailSpecialUseFolder(imap.JunkAttr); err == nil {
		t.Fatal("an absent special-use mailbox must not match an ordinary label")
	}
}

func TestGmailMonitorReadsSpecialUseWithoutCapability(t *testing.T) {
	c, err := newSyncClientConnection(t.Context(), gmailFixture(t), mailprovider.Gmail, gmailFixtureAddress, gmailFixturePassword, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	folders, err := c.FolderStatuses()
	if err != nil {
		t.Fatal(err)
	}
	want := map[string]string{
		"INBOX":              "inbox",
		"Drafts":             "",
		"[Gmail]/Entwuerfe":  "drafts",
		"[Gmail]/Gesendet":   "sent",
		"[Gmail]/Papierkorb": "trash",
	}
	if len(folders) != len(want) {
		t.Fatalf("unexpected folders: %+v", folders)
	}
	for _, folder := range folders {
		if role, ok := want[folder.Name]; !ok || role != folder.Role || folder.UIDValidity != 1 {
			t.Errorf("unexpected folder: %+v", folder)
		}
		delete(want, folder.Name)
	}
}

func gmailFixture(t *testing.T) net.Conn {
	t.Helper()
	clientConn, serverConn := net.Pipe()
	if err := clientConn.SetDeadline(time.Now().Add(5 * time.Second)); err != nil {
		t.Fatal(err)
	}
	done := make(chan error, 1)
	go func() {
		defer serverConn.Close()
		done <- serveGmailFixture(serverConn)
	}()
	t.Cleanup(func() {
		clientConn.Close()
		if err := <-done; err != nil && !errors.Is(err, io.EOF) && !errors.Is(err, io.ErrClosedPipe) {
			t.Errorf("Gmail fixture: %v", err)
		}
	})
	return clientConn
}

func serveGmailFixture(conn net.Conn) error {
	const caps = "IMAP4rev1 IDLE X-GM-EXT-1"
	const list = "* LIST (\\HasNoChildren) \"/\" INBOX\r\n" +
		"* LIST (\\HasNoChildren) \"/\" Drafts\r\n" +
		"* LIST (\\Noselect \\Drafts) \"/\" \"[Gmail]\"\r\n" +
		"* LIST (\\HasNoChildren \\Drafts) \"/\" \"[Gmail]/Entwuerfe\"\r\n" +
		"* LIST (\\HasNoChildren \\Sent) \"/\" \"[Gmail]/Gesendet\"\r\n" +
		"* LIST (\\HasNoChildren \\Trash) \"/\" \"[Gmail]/Papierkorb\"\r\n"
	if _, err := io.WriteString(conn, "* OK [CAPABILITY "+caps+"] ready\r\n"); err != nil {
		return err
	}
	reader := bufio.NewReader(conn)
	for {
		line, err := reader.ReadString('\n')
		if err != nil {
			return err
		}
		tag, command, _ := strings.Cut(strings.TrimSpace(line), " ")
		verb, args, _ := strings.Cut(command, " ")
		var data string
		switch verb {
		case "CAPABILITY":
			data = "* CAPABILITY " + caps + "\r\n"
		case "LOGIN":
			username, password, _ := strings.Cut(args, " ")
			if strings.Trim(username, "\"") != gmailFixtureAddress || strings.Trim(password, "\"") != gmailFixturePassword {
				return errors.New("unexpected mailbox login")
			}
		case "LIST":
			if strings.Contains(args, "RETURN") {
				return errors.New("client requested an unadvertised LIST extension")
			}
			data = list
		case "SELECT":
			data = "* 0 EXISTS\r\n* OK [UIDVALIDITY 1] valid\r\n"
		case "STATUS":
			mailbox, _, _ := strings.Cut(args, " (")
			data = "* STATUS " + mailbox + " (MESSAGES 0 UNSEEN 0 UIDNEXT 1 UIDVALIDITY 1)\r\n"
		case "LOGOUT":
			_, err := io.WriteString(conn, "* BYE closing\r\n"+tag+" OK logout\r\n")
			return err
		default:
			return fmt.Errorf("unexpected IMAP command %q", verb)
		}
		if _, err := io.WriteString(conn, data+tag+" OK done\r\n"); err != nil {
			return err
		}
	}
}
