# Adaptive request pacing

A provider's request limit is rarely known up front. Free tiers, shared
gateways and flex capacity change it, and most providers do not say what it
is: OpenRouter, NVIDIA NIM, Gemini and Bedrock send no rate-limit headers on a
successful response. The one signal every HTTP provider gives is a 429.

With `[ai] max_rps` unset, `QuotaManager` (`src/ai/quota.rs`) learns a pacing
rate from those 429s. A set `max_rps` paces at that rate as before, and `0`
does not pace at all.

## Signal

Only `AiErrorClass::RateLimit`, a 429, counts. Overload and gateway errors
(503, 504, 529) stay per-call transient errors: a 504 on a long generation
says nothing about the request rate. A 429 for an exhausted quota, such as a
free tier's daily cap, is not told apart from one for the request rate; the
floor below keeps it from doing lasting harm.

The CLI providers never report a rate limit, so they are never paced.

## Rate

Requests go out unpaced until the first 429. The rate is measured as the
requests sent over the last hour, or since start if that is shorter. Replies
can take several minutes, so a shorter window would mostly measure the gaps
between them.

Every rate pacing moves to is held before it counts as confirmed (see Hold).
A 429 then cuts the rate in one of two ways:

- **On a raised rate**, one above the last confirmed rate, the step only
  overshot. Pacing falls back to the confirmed rate.
- **On a confirmed rate**, or before any rate is confirmed, the limit is lower
  than that. Pacing halves the rate that failed, the lower of the current
  pacing rate and the measured rate, but never below one request a minute.

Either way the rate that failed becomes the ceiling estimate, and the new
rate settles and is then held.

## Settling

A 429 means the provider's window is exhausted, and every request sent into
it until it resets draws one too. With a limit of 40 requests a minute and 40
sent in 50 seconds, the next 10 seconds are all 429s. A short Retry-After lets
requests out again before the window has reset, and their 429s would cut the
new rate before it was ever tried.

So after a cut, pacing settles for one window of the new rate (see Hold) and
ignores the 429s of requests sent while it does, as it ignores those of
requests sent before the cut, which went out at the old rate. They still
trigger the `Retry-After` block. The window of the confirmed rate is the one
it was confirmed over, so it covers the provider's own window as long as the
rate does.

## Hold

A hold puts a rate to the test. Its window lasts `60 / rate` seconds, the
time 60 sends take at that rate, so every rate is confirmed by a sample of
about the same size: a minute at 1 req/s, twenty minutes at 0.05 req/s. The
floor keeps it at an hour or less. After a cut the hold begins once settling
ends; after a raise it begins at once.

The hold passes once its window has closed and every request sent in it has
its reply. Any reply but a 429 counts, including a 504 or another error. A
request that ends without a reply, because its review was cancelled or ran
out of time, is counted off by its `SendTicket` being dropped, or the hold
would wait for it forever. A 429 for a request sent in the window cuts the
rate.

Holding the confirmed rate again after falling back to it is what notices a
limit that has dropped below it: its 429 halves the rate. Without the re-test,
every 429 would be taken for an overshooting step.

## Ramp

When a hold passes, its rate is confirmed and raised: doubled, up to 90% of
the ceiling estimate, or at 90% or above raised by 10%. The raised rate is
held in turn.

With a fixed provider limit, the confirmed rate settles at about 90% of it.
A probe 10% above draws a 429, pacing falls back to the confirmed rate,
settles, holds it again and probes again. Each probe costs one 429 and its
`Retry-After` block, and the rate never drops below the confirmed one. A limit
that drops is found by the re-test, one that rises by the probes. Above 1000
req/s pacing stops.

## Dispatch

Every request takes a `SendTicket` from `QuotaManager::begin_send()` where it
goes out to the provider, and reports its end through `finish()`:

- `ConcurrencyLimitedProvider`, after its permit and pacing wait;
- `BackoffProvider`, when no dispatch gate below it sends the request;
- the Gemini proxy.

Response-cache hits never reach these, so they neither count as sends nor
confirm a rate. The daemon shares one `QuotaManager` across all reviews, so
it learns one rate for all of its traffic.

The global `Retry-After` block is unchanged and applies on top: a 429 still
stops every request until it has passed.

## Logging

A cut logs a warning, `Adaptive pacing: 429 at 0.733 req/s, back to 0.667
req/s` or `… down to 0.333 req/s`, and a passed hold logs `Adaptive pacing:
0.667 req/s held, up to 0.733 req/s`, so a run's log shows how the rate
moved.
