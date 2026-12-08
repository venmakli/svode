// A native, isolated stdio ACP peer. No provider/profile/network access.
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static void mark(const char *path) {
    FILE *file = fopen(path, "a");
    if (!file || fputs("ready\n", file) < 0 || fclose(file) != 0)
        _exit(90);
}

int main(int argc, char **argv) {
    char line[16384];
#ifdef ROOT_REPLACEMENT
    mark("switched");
    while (access("back", F_OK) != 0)
        usleep(10000);
    execl(argv[1], argv[1], argv[0], (char *)0);
    return 95;
#else
    int session_count = 0;
    unsigned long long pending[3] = {0};
    if (argc != 2)
        return 91;
    if (access("back", F_OK) == 0)
        mark("returned");
    while (fgets(line, sizeof(line), stdin) != NULL) {
        unsigned long long id = 0;
        sscanf(line, "{\"id\":%llu", &id);
        int session = strstr(line, "\"sessionId\":\"s1\"") ? 1 :
                      strstr(line, "\"sessionId\":\"s2\"") ? 2 : 0;
        if (strstr(line, "\"method\":\"initialize\"")) {
            printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{\"protocolVersion\":1,\"agentCapabilities\":{},\"agentInfo\":{\"name\":\"fixture\",\"version\":\"1\"}}}\n", id);
        } else if (strstr(line, "\"method\":\"session/new\"")) {
            printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{\"sessionId\":\"s%d\"}}\n", id, ++session_count);
        } else if (strstr(line, "\"method\":\"session/prompt\"")) {
            if (strstr(line, "\"text\":\"confirm\"")) {
                printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{\"stopReason\":\"end_turn\"}}\n", id);
            } else if (strstr(line, "\"text\":\"switch\"") ||
                       strstr(line, "\"text\":\"exit-root\"") ||
                       strstr(line, "\"text\":\"close-wire\"")) {
                mark("ready");
                while (access("go", F_OK) != 0)
                    usleep(10000);
                if (strstr(line, "\"text\":\"switch\"")) {
                    execl(argv[1], argv[1], argv[0], (char *)0);
                    return 92;
                } else if (strstr(line, "\"text\":\"exit-root\"")) {
                    // The old connection's descendant keeps stdout open
                    // after root exit, but does not leave the owned tree.
                    pid_t child = fork();
                    if (child < 0) return 93;
                    if (child == 0) { sleep(30); _exit(0); }
                    return 0;
                } else {
                    close(STDOUT_FILENO);
                    while (fgets(line, sizeof(line), stdin) != NULL) {}
                    return 0;
                }
            } else if (session != 0) {
                pending[session] = id;
                mark(session == 1 ? "1" : "2");
            }
        } else if (strstr(line, "\"method\":\"session/cancel\"") && session != 0) {
            if (pending[session] != 0) {
                printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{\"stopReason\":\"cancelled\"}}\n", pending[session]);
                pending[session] = 0;
            }
        }
        if (fflush(stdout) != 0)
            return 94;
    }
#endif
    return 0;
}
