## What and why

One paragraph: what changes and what problem it solves. Reference the issue
if there is one (e.g. "Closes #12").

## Verification

- [ ] `make test` green (full suite incl. e2e)
- [ ] `make lint` clean (`clippy -D warnings`)
- [ ] `make fmt-check` clean
- [ ] Docs updated if behavior changed (flag table, error codes, metric
      names, FUNCTION_GUIDE)

If performance-relevant: `make bench` before/after numbers.

## Notes for reviewers

Anything unusual — vendored dependency changes, contract changes, test
gating (e.g. `EDGEWASM_TEST_REDIS_URL`), migration steps.
