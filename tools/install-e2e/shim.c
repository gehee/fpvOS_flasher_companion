/* The test's /etc: the receiver reads the installed bundle's hash there. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#undef fopen
FILE *shim_fopen(const char *path, const char *mode)
{
	const char *etc = getenv("SHIM_INSTALLED");
	if (etc && !strcmp(path, "/etc/fpvos-installed-sha256"))
		return fopen(etc, mode);
	return fopen(path, mode);
}
