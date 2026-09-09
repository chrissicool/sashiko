# Resource management

Review the patch for resource bugs: memory leaks, use-after-free, double frees, uninitialised variables, and unbalanced lifecycle operations (allocate -> initialise -> use -> teardown -> free), on error paths as much as on the normal path. Follow every allocation, descriptor and reference the patch creates or releases to the point where it is released, and check that nothing still reaches it afterwards.
