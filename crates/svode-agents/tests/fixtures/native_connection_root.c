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
    int exclusive_fixture = argc == 3 && strcmp(argv[2], "unique-sessions") == 0;
    if (argc != 2 && !exclusive_fixture)
        return 91;
    char sessions[3][64], paths[3][128], trace_name[64];
    snprintf(trace_name, sizeof(trace_name), "wire-%ld", (long)getpid());
    for (int i = 1; i <= 2; i++) {
        if (exclusive_fixture)
            snprintf(sessions[i], sizeof(sessions[i]), "s%ld-%d", (long)getpid(), i);
        else
            snprintf(sessions[i], sizeof(sessions[i]), "s%d", i);
        snprintf(paths[i], sizeof(paths[i]), "\"sessionId\":\"%s\"", sessions[i]);
    }
    if (access("back", F_OK) == 0)
        mark("returned");
    while (fgets(line, sizeof(line), stdin) != NULL) {
        if (exclusive_fixture) {
            FILE *trace = fopen(trace_name, "a");
            if (!trace || fputs(line, trace) < 0 || fclose(trace) != 0)
                return 96;
        }
        unsigned long long id = 0;
        sscanf(line, "{\"id\":%llu", &id);
        int session = strstr(line, paths[1]) ? 1 : strstr(line, paths[2]) ? 2 : 0;
        if (strstr(line, "\"method\":\"initialize\"")) {
            printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{\"protocolVersion\":1,\"agentCapabilities\":%s,\"agentInfo\":{\"name\":\"fixture\",\"version\":\"1\"}}}\n", id,
                   exclusive_fixture ? "{\"loadSession\":true,\"sessionCapabilities\":{\"list\":{},\"close\":{},\"delete\":{}}}" : "{}");
        } else if (strstr(line, "\"method\":\"session/new\"")) {
            ++session_count;
            if (exclusive_fixture) {
                if (session_count > 2) return 97;
                printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{\"sessionId\":\"%s\"}}\n", id, sessions[session_count]);
            } else {
                printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{\"sessionId\":\"s%d\"}}\n", id, session_count);
            }
        } else if (exclusive_fixture && strstr(line, "\"method\":\"session/list\"")) {
            printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{\"sessions\":[]}}\n", id);
        } else if (exclusive_fixture &&
                   (strstr(line, "\"method\":\"session/close\"") ||
                    strstr(line, "\"method\":\"session/delete\"") ||
                    strstr(line, "\"method\":\"session/load\""))) {
            printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{}}\n", id);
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
                mark(exclusive_fixture ? sessions[session] : (session == 1 ? "1" : "2"));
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
