Local synthetic compatibility data, never production keys or mailboxes.

- schema.sql: exact raw ddl constant from internal/components/auth/service.go.
- rows.sql: pg_dump --data-only --column-inserts of a fresh schema written by
  Go Service.New (32 zero key bytes), LinkIdentity, SaveAccount, SaveMailbox
  and Put. Schema qualifiers stripped, embedded newline in scope preserved.
  Record keys are Go Hash("go-" + kind). PKCE verifier is
  abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQ. Expires 2099-01-01 UTC.
- flow.txt: idclient-go 1181d4b686c2 Client.encode of state, verifier, nonce,
  /inbox?x=1&y=2, Unix 1700000000; key [32]byte{7}, client app_mail,
  callback https://mail.example.com/api/auth/id/callback.
- loopback-test.der and modulus.txt: disposable RSA-2048 key and base64url
  modulus generated for the test-only local OpenID provider.
