// Isolated native ACP wire fixture for the accepting host's first prompt.
// No provider, credentials, profile or network access.
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static void mark(const char *path, const char *name) {
    FILE *file = fopen(path, "a");
    if (!file || fprintf(file, "%s\n", name) < 0 || fclose(file) != 0)
        _exit(90);
}

static void created(unsigned long long id, int count) {
    printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{\"sessionId\":\"new%ld-%d\"}}\n",
           id, (long)getpid(), count);
    if (fflush(stdout) != 0)
        _exit(91);
}

int main(int argc, char **argv) {
    if (argc < 5 || argc > 6)
        return 92;
    const char *log = argv[1], *gate = argv[2], *change = argv[3], *replacement = argv[4];
    char line[16384];
    int sessions = 0, prompts = 0;
#ifdef ROOT_REPLACEMENT
    if (argc != 6)
        return 93;
    // This is the same actual child and pipes, but another loaded native
    // image. Complete the outstanding session/new without another call.
    mark(log, "fixture/root-changed");
    created(strtoull(argv[5], NULL, 10), ++sessions);
#else
    if (argc != 5)
        return 94;
#endif
    while (fgets(line, sizeof(line), stdin)) {
        unsigned long long id = 0;
        sscanf(line, "{\"id\":%llu", &id);
        char *method = strstr(line, "\"method\":\"");
        if (!method)
            return 95;
        method += strlen("\"method\":\"");
        char *end = strchr(method, '"');
        if (!end)
            return 96;
        *end = '\0';
        mark(log, method);
        if (strcmp(method, "initialize") == 0) {
            printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{\"protocolVersion\":1,\"agentCapabilities\":{\"loadSession\":true,\"sessionCapabilities\":{\"close\":{},\"delete\":{}}},\"agentInfo\":{\"name\":\"fixture\",\"version\":\"1\"}}}\n", id);
        } else if (strcmp(method, "session/new") == 0) {
#ifndef ROOT_REPLACEMENT
            // initialize has already replied and the actual connection
            // captured its root. Change only now, before the first prompt.
            if (access(change, F_OK) == 0) {
                char request[32];
                snprintf(request, sizeof(request), "%llu", id);
                execl(replacement, replacement, log, gate, change, replacement, request, (char *)0);
                return 97;
            }
#endif
            created(id, ++sessions);
        } else if (strcmp(method, "session/prompt") == 0) {
            char reply[4096];
            if (snprintf(reply, sizeof(reply), "%s.%d", gate, ++prompts) >= sizeof(reply))
                return 98;
            while (access(reply, F_OK) != 0)
                usleep(10000);
            printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{\"stopReason\":\"end_turn\"}}\n", id);
        } else if (strcmp(method, "session/close") == 0 ||
                   strcmp(method, "session/delete") == 0 ||
                   strcmp(method, "session/load") == 0) {
            printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{}}\n", id);
        }
        if (fflush(stdout) != 0)
            return 99;
    }
    return 0;
}
