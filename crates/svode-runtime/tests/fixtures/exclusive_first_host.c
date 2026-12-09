// Isolated native ACP wire fixture for the accepting host's first and continued prompts.
// No provider, credentials, profile or network access.
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <signal.h>
#include <stddef.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <stdint.h>
#include <arpa/inet.h>
#include <fcntl.h>

// Optional fixture-only private Unix peer. The same long-lived native
// child connects once at initialization and again after the accepted
// prompt reaches the wire. It retains both independent sockets, not ACP
// pipes. Its own end gate can prove peer loss with the root still active.
static int open_fixture_peer(const char *path) {
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    struct sockaddr_un address = {0};
    address.sun_family = AF_UNIX;
    if (fd < 0 || strlen(path) >= sizeof(address.sun_path))
        _exit(112);
    strcpy(address.sun_path, path);
    socklen_t length = offsetof(struct sockaddr_un, sun_path) + strlen(path) + 1;
#ifdef __APPLE__
    address.sun_len = length;
#endif
    if (connect(fd, (struct sockaddr *)&address, length) != 0)
        _exit(113);
    return fd;
}

static void peer_late_gate(char *gate, size_t size, const char *end, pid_t root) {
    if (snprintf(gate, size, "%s.late-%ld", end, (long)root) >= size)
        _exit(114);
}

// Optional fixture-only R2 exchange. The authenticated child sends
// literal localhost test messages; the parent never impersonates its peer.
static void transfer_all(int fd, void *buf, size_t len, int writing) {
    char *bytes = buf;
    while (len) {
        ssize_t count = writing ? write(fd, bytes, len) : read(fd, bytes, len);
        if (count <= 0) _exit(115);
        bytes += count;
        len -= (size_t)count;
    }
}

// Fixture-only reception of a bounded, exact R2 JSON reply body. The
// complete Svode guide exceeds the 16 KiB inline control-frame limit.
static void fixture_control(int fd, const char *json) {
    uint32_t length = htonl((uint32_t)strlen(json) + 1);
    char kind = 'J';
    transfer_all(fd, &length, sizeof(length), 1);
    transfer_all(fd, &kind, 1, 1);
    transfer_all(fd, (void *)json, strlen(json), 1);
}

static unsigned long long fixture_number(const char *json, const char *key) {
    const char *value = strstr(json, key);
    if (!value) _exit(125);
    value += strlen(key);
    char *end;
    unsigned long long number = strtoull(value, &end, 10);
    if (end == value) _exit(125);
    return number;
}

static size_t fixture_reply_body(int fd, char *bytes, size_t capacity) {
    unsigned long long stream = fixture_number(bytes, "\"streamId\":");
    unsigned long long expected = fixture_number(bytes, "\"length\":");
    if (stream > UINT32_MAX || expected >= capacity) _exit(126);
    char control[256], kind;
    snprintf(control, sizeof(control), "{\"type\":\"stream_credit\",\"stream_id\":%llu,\"consumed\":0}", stream);
    fixture_control(fd, control);
    size_t received = 0;
    while (received < expected) {
        uint32_t length, id;
        unsigned char offset[8];
        transfer_all(fd, &length, sizeof(length), 0);
        transfer_all(fd, &kind, 1, 0);
        size_t size = ntohl(length);
        if (kind != 'B' || size <= 13 || size - 13 > expected - received) _exit(127);
        transfer_all(fd, &id, sizeof(id), 0);
        transfer_all(fd, offset, sizeof(offset), 0);
        unsigned long long position = 0;
        for (size_t i = 0; i < sizeof(offset); i++) position = (position << 8) | offset[i];
        if (ntohl(id) != stream || position != received) _exit(128);
        transfer_all(fd, bytes + received, size - 13, 0);
        received += size - 13;
    }
    uint32_t length;
    transfer_all(fd, &length, sizeof(length), 0);
    transfer_all(fd, &kind, 1, 0);
    size_t size = ntohl(length);
    if (kind != 'J' || size < 2 || size > sizeof(control)) _exit(129);
    transfer_all(fd, control, size - 1, 0);
    control[size - 1] = 0;
    if (!strstr(control, "\"type\":\"stream_end\"") ||
        !strstr(control, "\"reason\":\"complete\"") ||
        fixture_number(control, "\"stream_id\":") != stream ||
        fixture_number(control, "\"offset\":") != expected) _exit(130);
    snprintf(control, sizeof(control), "{\"type\":\"stream_released\",\"stream_id\":%llu}", stream);
    fixture_control(fd, control);
    return received;
}

static void fixture_agent_exchange(int fd, const char *prefix, const char *end, pid_t root) {
    // The complete read-only Svode guide is larger than 16 KiB.
    char request[4096], response[4096], temporary[4096], bytes[65536];
    for (int n = 1; getppid() == root && access(end, F_OK) != 0; n++) {
        if (snprintf(request, sizeof(request), "%s.%d.request", prefix, n) >= sizeof(request) ||
            snprintf(response, sizeof(response), "%s.%d.response", prefix, n) >= sizeof(response) ||
            snprintf(temporary, sizeof(temporary), "%s.%d.tmp", prefix, n) >= sizeof(temporary))
            _exit(116);
        while (getppid() == root && access(end, F_OK) != 0 && access(request, F_OK) != 0)
            usleep(10000);
        if (getppid() != root || access(end, F_OK) == 0) return;
        FILE *input = fopen(request, "rb");
        if (!input) _exit(117);
        size_t size = fread(bytes, 1, sizeof(bytes), input);
        if (ferror(input) || !feof(input) || fclose(input) != 0 || size == 0) _exit(118);
        uint32_t length = htonl((uint32_t)size + 1);
        char kind = 'J';
        transfer_all(fd, &length, sizeof(length), 1);
        transfer_all(fd, &kind, 1, 1);
        transfer_all(fd, bytes, size, 1);
        transfer_all(fd, &length, sizeof(length), 0);
        size = ntohl(length);
        transfer_all(fd, &kind, 1, 0);
        if (kind != 'J' || size < 2 || size > sizeof(bytes) + 1) _exit(119);
        transfer_all(fd, bytes, size - 1, 0);
        size_t output_size = size - 1;
        if (output_size >= sizeof(bytes)) _exit(119);
        bytes[output_size] = 0;
        if (strstr(bytes, "\"status\":\"body\""))
            output_size = fixture_reply_body(fd, bytes, sizeof(bytes));
        FILE *output = fopen(temporary, "wb");
        if (!output || fwrite(bytes, 1, output_size, output) != output_size ||
            fclose(output) != 0 || rename(temporary, response) != 0) _exit(120);
    }
}

static void connect_fixture_peer(void) {
    const char *path = getenv("SVODE_FIXTURE_AGENT_SOCKET");
    const char *end = getenv("SVODE_FIXTURE_PEER_END");
    if (!path || !end)
        return;
    signal(SIGCHLD, SIG_IGN);
    pid_t root = getpid(), child = fork();
    if (child < 0)
        _exit(111);
    if (child != 0)
        return;
    close(STDIN_FILENO);
    close(STDOUT_FILENO);
    close(STDERR_FILENO);
    char gate[4096];
    peer_late_gate(gate, sizeof(gate), end, root);
    int early = open_fixture_peer(path);
    while (getppid() == root && access(end, F_OK) != 0 && access(gate, F_OK) != 0)
        usleep(10000);
    if (getppid() == root && access(end, F_OK) != 0) {
        // The optional stdio fixture runs the actual MCP binary as the
        // native descendant after prompt acceptance, not a second R2 client.
        const char *mcp = getenv("SVODE_FIXTURE_MCP_BINARY");
        if (mcp) {
            const char *exchange = getenv("SVODE_FIXTURE_R2_EXCHANGE");
            char input[4096], output[4096], error[4096];
            if (!exchange ||
                snprintf(input, sizeof(input), "%s.stdin", exchange) >= sizeof(input) ||
                snprintf(output, sizeof(output), "%s.stdout", exchange) >= sizeof(output) ||
                snprintf(error, sizeof(error), "%s.stderr", exchange) >= sizeof(error))
                _exit(125);
            close(early);
            if (open(input, O_RDONLY) != STDIN_FILENO ||
                open(output, O_WRONLY | O_CREAT | O_TRUNC, 0600) != STDOUT_FILENO ||
                open(error, O_WRONLY | O_CREAT | O_TRUNC, 0600) != STDERR_FILENO)
                _exit(126);
            // The actual managed launch supplies the token in its
            // environment; the installed launcher must select the server
            // automatically even when its config has no explicit flag.
            execl(mcp, mcp, (char *)0);
            _exit(127);
        }
        int late = open_fixture_peer(path);
        const char *exchange = getenv("SVODE_FIXTURE_R2_EXCHANGE");
        if (exchange)
            fixture_agent_exchange(late, exchange, end, root);
        else
            while (getppid() == root && access(end, F_OK) != 0)
                usleep(10000);
        close(late);
    }
    close(early);
    _exit(0);
}

static void mark(const char *path, const char *name) {
    FILE *file = fopen(path, "a");
    if (!file || fprintf(file, "%s\n", name) < 0 || fclose(file) != 0)
        _exit(90);
}

static void permit_fixture_peer_prompt(void) {
    const char *end = getenv("SVODE_FIXTURE_PEER_END");
    if (!end)
        return;
    char gate[4096];
    peer_late_gate(gate, sizeof(gate), end, getpid());
    mark(gate, "prompt");
}

static void created(unsigned long long id, int count) {
    printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{\"sessionId\":\"new%ld-%d\"}}\n",
           id, (long)getpid(), count);
    if (fflush(stdout) != 0)
        _exit(91);
}

#ifdef NATIVE_TERMINAL_BRIDGE
int main(int argc, char **argv) {
    if (argc != 5) return 121;
    pid_t root = getpid();
    pid_t child = fork();
    if (child < 0) return 122;
    if (child == 0) {
        while (getppid() == root && access(argv[3], F_OK) != 0 && access(argv[4], F_OK) != 0)
            usleep(10000);
        if (getppid() != root || access(argv[3], F_OK) == 0) _exit(0);
        int peer = open_fixture_peer(argv[1]);
        fixture_agent_exchange(peer, argv[2], argv[3], root);
        close(peer);
        _exit(0);
    }
    int status;
    if (waitpid(child, &status, 0) != child) return 123;
    return WIFEXITED(status) ? WEXITSTATUS(status) : 124;
}
#else
int main(int argc, char **argv) {
    if (argc < 5 || argc > 7)
        return 92;
    const char *log = argv[1], *gate = argv[2], *change = argv[3], *replacement = argv[4];
    const char *settings_old = "{\"configOptions\":[{\"id\":\"model\",\"name\":\"Model\",\"category\":\"model\",\"type\":\"select\",\"currentValue\":\"old\",\"options\":[{\"value\":\"old\",\"name\":\"Old\"},{\"value\":\"next\",\"name\":\"Next\"}]}]}";
    const char *settings_next = "{\"configOptions\":[{\"id\":\"model\",\"name\":\"Model\",\"category\":\"model\",\"type\":\"select\",\"currentValue\":\"next\",\"options\":[{\"value\":\"old\",\"name\":\"Old\"},{\"value\":\"next\",\"name\":\"Next\"}]}]}";
    char line[16384];
    int sessions = 0, prompts = 0;
#ifdef ROOT_REPLACEMENT
    if (argc != 6 && argc != 7)
        return 93;
    // This is the same actual child and pipes, but another loaded native
    // image. Complete the outstanding session/new or load without another call.
    mark(log, "fixture/root-changed");
    if (argc == 7 && strcmp(argv[6], "prompt") == 0) {
        char reply[4096];
        if (snprintf(reply, sizeof(reply), "%s.%d", gate, ++prompts) >= sizeof(reply))
            return 108;
        while (access(reply, F_OK) != 0)
            usleep(10000);
        printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{\"stopReason\":\"end_turn\"}}\n", strtoull(argv[5], NULL, 10));
        fflush(stdout);
    } else if (argc == 7 && strcmp(argv[6], "load") == 0) {
        printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{}}\n", strtoull(argv[5], NULL, 10));
        fflush(stdout);
    } else {
        created(strtoull(argv[5], NULL, 10), ++sessions);
    }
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
            connect_fixture_peer();
            char mode[4096];
            if (snprintf(mode, sizeof(mode), "%s.resume-mode", gate) >= sizeof(mode))
                return 107;
            const char *capabilities = access(mode, F_OK) == 0 ?
                "{\"sessionCapabilities\":{\"resume\":{},\"list\":{},\"close\":{},\"delete\":{}}}" :
                "{\"loadSession\":true,\"sessionCapabilities\":{\"list\":{},\"close\":{},\"delete\":{}}}";
            printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{\"protocolVersion\":1,\"agentCapabilities\":%s,\"agentInfo\":{\"name\":\"fixture\",\"version\":\"1\"}}}\n", id, capabilities);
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
        } else if (strcmp(method, "session/list") == 0) {
            char path[4096], result[16384];
            if (snprintf(path, sizeof(path), "%s.catalog", gate) >= sizeof(path))
                return 100;
            FILE *file = fopen(path, "r");
            const char *body = "{\"sessions\":[]}";
            if (file) {
                if (!fgets(result, sizeof(result), file) || fclose(file) != 0)
                    return 101;
                body = result;
            }
            printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":%s}\n", id, body);
        } else if (strcmp(method, "session/load") == 0 || strcmp(method, "session/resume") == 0) {
            // Log the exact requested existing session id independently of
            // the method trace, not a codec or catalogue stand-in.
            char *session = strstr(end + 1, "\"sessionId\":\"");
            if (!session)
                return 102;
            session += strlen("\"sessionId\":\"");
            char *session_end = strchr(session, '"');
            if (!session_end)
                return 103;
            *session_end = '\0';
            char path[4096], wait[4096];
            if (snprintf(path, sizeof(path), "%s.loaded", gate) >= sizeof(path)
                || snprintf(wait, sizeof(wait), "%s.load-wait", gate) >= sizeof(wait))
                return 104;
            mark(path, session);
            char pid[32];
            snprintf(pid, sizeof(pid), "%ld", (long)getpid());
            if (snprintf(path, sizeof(path), "%s.load-pids", gate) >= sizeof(path))
                return 106;
            mark(path, pid);
            while (access(wait, F_OK) == 0)
                usleep(10000);
#ifndef ROOT_REPLACEMENT
            if (access(change, F_OK) == 0) {
                char request[32];
                snprintf(request, sizeof(request), "%llu", id);
                execl(replacement, replacement, log, gate, change, replacement, request, "load", (char *)0);
                return 105;
            }
#endif
            if (strcmp(method, "session/load") == 0)
                printf("{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"%s\",\"update\":{\"sessionUpdate\":\"user_message_chunk\",\"content\":{\"type\":\"text\",\"text\":\"Earlier history\"}}}}\n", session);
            printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":%s}\n", id, settings_old);
        } else if (strcmp(method, "session/set_config_option") == 0) {
            printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":%s}\n", id, settings_next);
        } else if (strcmp(method, "session/prompt") == 0) {
            permit_fixture_peer_prompt();
            char reply[4096];
            if (snprintf(reply, sizeof(reply), "%s.%d", gate, ++prompts) >= sizeof(reply))
                return 98;
            while (access(reply, F_OK) != 0) {
#ifndef ROOT_REPLACEMENT
                char change_during_prompt[4096];
                if (snprintf(change_during_prompt, sizeof(change_during_prompt), "%s.change-during-prompt", gate) >= sizeof(change_during_prompt))
                    return 109;
                if (access(change_during_prompt, F_OK) == 0) {
                    char request[32];
                    snprintf(request, sizeof(request), "%llu", id);
                    execl(replacement, replacement, log, gate, change, replacement, request, "prompt", (char *)0);
                    return 110;
                }
#endif
                usleep(10000);
            }
            printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{\"stopReason\":\"end_turn\"}}\n", id);
        } else if (strcmp(method, "session/close") == 0 ||
                   strcmp(method, "session/delete") == 0) {
            printf("{\"jsonrpc\":\"2.0\",\"id\":%llu,\"result\":{}}\n", id);
        }
        if (fflush(stdout) != 0)
            return 99;
    }
    return 0;
}

#endif
