# keychat-relay-gas: ext/src/gas.rs

Pay to nostr-rs-relay with cashu by grpc authorization server

### GAS author trust boundary

For admitted kind 1059 events, the GAS stream forwards `author_pubkey` as the raw
32-byte outer signing public key from `EventRequest.event.pubkey`. NIP-42 session
identity is independent. Missing and incorrectly sized keys are omitted.

The upstream relay verifies the canonical event ID and Schnorr signature for
WebSocket events before sending the admission RPC. GAS relies on that verification
and checks the key length. Restrict access to both RPCs to trusted peers.
Consumers should use this metadata for push suppression only from explicitly
trusted GAS sources whose upstream verification path has been verified.

##### Tip: rust nightly required

# keychat-relay-sas: ext/src/sas.rs

Pay to api with cashu by storage authorization server

##### Nginx conf
```ini
location ^~/api/ {
               proxy_pass  http://127.0.0.1:3001/;
               proxy_set_header Host $proxy_host;
               proxy_set_header X-Real-IP $remote_addr;
               proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
               proxy_http_version 1.1;
           }
```
