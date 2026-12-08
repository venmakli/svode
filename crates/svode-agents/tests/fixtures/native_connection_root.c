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
    int continued_load = argc == 3 && strcmp(argv[2], "continued-load") == 0;
    int continued_resume = argc == 3 && strcmp(argv[2], "continued-resume") == 0;
    int continued = continued_load || continued_resume;
    int exclusive_fixture = continued || (argc == 3 && strcmp(argv[2], "unique-sessions") == 0);
    if (argc != 2 && !exclusive_fixture)
        return 91;
    const char *settings_old = "{\"configOptions\":[{\"id\":\"model\",\"name\":\"Model\",\"category\":\"model\",\"type\":\"select\",\"currentValue\":\"old\",\"options\":[{\"value\":\"old\",\"name\":\"Old\"},{\"value\":\"next\",\"name\":\"Next\"}]}]}";
    const char *settings_next = "{\"configOptions\":[{\"id\":\"model\",\"name\":\"Model\",\"category\":\"model\",\"type\":\"select\",\"currentValue\":\"next\",\"options\":[{\"value\":\"old\",\"name\":\"Old\"},{\"value\":\"next\",\"name\":\"Next\"}]}]}";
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
                   continued_resume ? "{\"sessionCapabilities\":{\"resume\":{},\"list\":{},\"close\":{},\"delete\":{}}}" :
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
        } else if (continued &&
                   (strstr(line, "\"method\":\"session/load\"") ||
                    strstr(line, "\"method\":\"session/resume\""))) {
            // The actual reopened ID belongs to the selected existing
            // source, not this native root's newly generated session IDs.
            char *key = strstr(line, "\"sessionId\":\"");
            if (!key) return 98;
            key += strlen("\"sessionId\":\"");
            char *end = strchr(key, '"');
            if (!end || end == key || (size_t)(end - key) >= sizeof(sessions[1])) return 98;
            if ((size_t)(end - key) == strlen("refuse-wire") &&
                strncmp(key, "refuse-wire", strlen("refuse-wire")) == 0) {
                printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"error\":{\"code\":-32001,\"message\":\"fixture refused open\"}}\n", id);
            } else {
                memcpy(sessions[1], key, (size_t)(end - key));
                sessions[1][end - key] = '\0';
                snprintf(paths[1], sizeof(paths[1]), "\"sessionId\":\"%s\"", sessions[1]);
                if (continued_load && strstr(line, "\"method\":\"session/load\"")) {
                    printf("{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"%s\",\"update\":{\"sessionUpdate\":\"user_message_chunk\",\"content\":{\"type\":\"text\",\"text\":\"Earlier history\"}}}}\n", sessions[1]);
                }
                printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":%s}\n", id, settings_old);
            }
        } else if (continued && strstr(line, "\"method\":\"session/set_config_option\"")) {
            printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":%s}\n", id, settings_next);
        } else if (continued && strstr(line, "\"method\":\"session/close\"") &&
                   access("pause-close", F_OK) == 0) {
            while (access("allow-close", F_OK) != 0)
                usleep(10000);
            printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{}}\n", id);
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
