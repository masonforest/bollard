# Bollard

A cross-chain order book with real settlement, finalized on Bitcoin.

- What trades are options: a maker's promise to deliver a coin on its chain, backed by BLRD the maker stakes, which must be worth 150% of what it issued at the ledger's own prices. Holders send, receive and trade options instantly and for free, and exercise them to take the coin out. Holders never need BLRD.
- Coins move on chain only for deposits (buy options with the coin) and exercises (the issuer delivers, or loses a share of its stake to the holder). Anyone may deliver in the issuer's place and take that share.
- Every account picks a currency. A send to someone who uses another currency converts on the book in the same entry. Every market is quoted in USDC.
- Accounts are passkeys (P-256) or secp256k1 keys.
- One leader at a time sequences everything in milliseconds. Bitcoin picks the leader: a fee-weighted lottery run through OP_RETURN entries. Each leader hands off to the next in the log, and is paid for it. Winning entries also name the log they hold, which makes an epoch final, normally two blocks after it began.
- One binary, one Postgres database, one Bitcoin RPC. Chain adapters for the rest.

The design doc has the rules in full; this repository is the node.

## Run a node

```sh
cargo build --release
bollard keygen                      # node key = Bollard account = Bitcoin address
createdb bollard
DATABASE_URL=postgres://localhost/bollard BOLLARD_KEY=<secret> \
GENESIS_HEIGHT=<height> GENESIS_LEADER=<pubkey> GENESIS_LEADER_URL=http://bollard.exchange \
bollard run
```

A node follows the leader by default. To stand for leader, send a little bitcoin to the node's address and enter the lottery:

```sh
PUBLIC_IP=<your ip> bollard enter --fee 2000
```

The fee is the entry's weight. The block that includes it runs the draw; if you win, your node starts sequencing when the previous leader hands off, seconds after that block arrives. Your reward is minted when you hand off in turn, so keep the node running through the next block.

## Make a market

```sh
bollard keygen
# stake 10 BLRD; one pool backs everything you issue
bollard tx --node https://mainnet.bollard.exchange stake --amount 1000000000
# issue 1 BTC of options
bollard tx mint --asset btc:BTC --quantity 100000000
# take deposits on a chain: people pay your address (an xpub gives each one its own) and
# the matching options are minted against your stake as they claim
bollard tx set-receive-address --chain btc --address xpub...
bollard tx set-receive-address --chain eth --address 0x...
# or rest them on the ledger against dollars
bollard tx place-order --market btc:BTC/eth:USDC --side sell --settle 0 --quantity 100000000 --price 9000000000000 --expiry-height 980000
```

The website is for holders and takers only: create a passkey, deposit, send, take orders, exercise to withdraw. Making happens here, in the CLI, because a maker must act while nobody has a browser open.

Amounts are in atoms: sats, gwei, 10^-6 USDC, 10^-6 of a vault share, rill (10^-8 BLRD). Assets: bitcoin; ETH, USDC and USDT on Ethereum; USDC and the Gauntlet USDC Prime vault share on Base. Prices are quote atoms per 100,000,000 base atoms.

## Layout

- `schema/bollard.fbs` — the wire format (FlatBuffers). Signed bytes are canonical.
- `src/apply.rs` — the state transition; the only code that changes state. `src/ledger.rs` holds the option balances.
- `src/consensus.rs` — who may write what, what is final, which branch to keep. Pure functions.
- `src/lottery.rs`, `src/bitcoin_watch.rs` — entries, the draw, epochs.
- `src/node.rs` — leader sequencing, handoffs, follower replay, branch switching, settlement checks.
- `src/chain/` — Bitcoin and EVM adapters.
- `src/api.rs` — HTTP API and server-sent event streams.
- `web/wallet` — the passkey wallet; `web/dashboard` — the Pro view (book, charts, issuing).
- `deploy/` — nginx, OpenRC and the deploy script for the Alpine host.
