# Locking and synchronization

Review the patch for concurrency bugs: state that two contexts can reach at the same time without the synchronisation that protects it, locks taken in an order that can deadlock, a check whose result is relied on after it may have changed, and an object torn down while another context can still reach it.
