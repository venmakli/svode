// Finder launches this signed, UI-less helper inside Svode.app. Resolve only
// the sibling shipped in the same bundle, with no inherited command arguments.
#import <Foundation/Foundation.h>
#include <unistd.h>

int main(void) {
    @autoreleasepool {
        NSURL *helpers = NSBundle.mainBundle.bundleURL.URLByDeletingLastPathComponent;
        NSURL *contents = helpers.URLByDeletingLastPathComponent;
        NSURL *server = [contents URLByAppendingPathComponent:@"MacOS/svode-server"];
        const char *path = server.fileSystemRepresentation;
        execl(path, path, "--check-server", (char *)NULL);
        return 1;
    }
}
