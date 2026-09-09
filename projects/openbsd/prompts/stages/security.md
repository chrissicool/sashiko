# Security audit

Look for security vulnerabilities: buffer overflows, out-of-bounds reads and writes, integer overflows in size or length arithmetic, privilege-escalation vectors, time-of-check-to-time-of-use (TOCTOU) races, and information leaks. Find every point where untrusted input reaches the code the patch changes, check that lengths and bounds are validated before use and hold against malicious input, and check that the change does not weaken a protection the code relies on.
