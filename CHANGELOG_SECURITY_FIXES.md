# Bug fixes and security fixes (2026-12-23)

1. Mock partial fills: integer quantities were rounded to 0. Fills now round down to the contract's quantity step.
2. Mock market orders: average_fill_price is now None instead of 0.
3. Dashboard: every endpoint now needs a Bearer token (DASHBOARD_API_TOKEN). Requests are refused if it isn't set, actor comes from the authenticated identity, and it listens on 127.0.0.1 by default.
4. Order executor: no SQLite write lock is held across network calls. A draft order row is saved before submitting, and the poll loop handles rate limits and other exchange errors.
5. Strategy attribution: kept on the network-error recovery path, and the upsert uses COALESCE.
6. Hyperliquid: duplicate-proof order IDs; FOK rejected; partial fills recorded correctly; prices rounded to valid precision; cancel without an exchange order ID refused; reconnects are locked.
7. Bybit: the websocket survives unexpected errors and bad messages, subscribes only after auth succeeds, and cancel no longer makes up order data.
8. Binance: futures average fill price fixed; unknown statuses raise an error.
9. Backtest: reduce-only orders can no longer grow a position; limit prices round in the side's safe direction; the contract multiplier is applied consistently.

Verification: pytest and some dependencies (FastAPI, httpx, websockets) weren't available, so the tests were run with a stand-in runner. Dashboard route tests haven't been run yet. Run the full `pytest` locally before going live.

## Second round (2026-12-23)
10. Feishu and DingTalk alert channels, with signed-webhook support. Secrets are hidden in logs.
11. Standalone reconciliation service (`python -m execution.reconciliation_service`): compares positions, balances and open orders with the exchange on a timer. A mismatch halts trading and sends an alert; repeated failures to reach the exchange also send an alert; the same alert is sent at most once every 10 minutes.
12. Test dependencies completed, GitHub Actions CI, `scripts/run_tests.sh`, and a China pip mirror documented. Fixed `test_backtest_no_lookahead`: the risk limits in the test were too small, so no trades happened.

## Third round (2026-12-23, fixing the 10 failures from the user's local pytest run)
13. Binance/Bybit: placing an order for an unknown symbol now raises InvalidSymbolError. Binance spot get_trading_rules now matches by name (it used to take the first entry).
14. Hyperliquid conformance test: the fake exchange now returns allMids (the adapter itself was correct).
15. Dashboard: fixed the SQLite cross-thread error (check_same_thread=False, one connection per request); the mock exchange state is shared within the process; reference prices ignore fills with price 0; the rebalance test's seed funds are now within the risk limits.

## Fourth round (2026-12-23): fully automatic trading + paper trading
16. Paper trading exchange `paper` (real public prices, simulated fills, fees, PnL, persisted account).
17. Automatic runner `python -m execution.auto_trader`: modes AUTO / APPROVAL / PAUSED, kill switch, flatten all, auto-pause after repeated errors, single-instance lock, refuses real exchanges by default.
18. Dashboard "全自动交易" panel and endpoints; docker-compose services auto_trader / reconciliation.
19. Reconciliation no longer reports position changes that local orders explain as anomalies.
