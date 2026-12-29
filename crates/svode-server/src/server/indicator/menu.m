// AppKit owns presentation and keyboard navigation. The shared observer sends
// display values, never a server connection or a Stop confirmation token.
#import <AppKit/AppKit.h>

typedef const char *(*Poll)(void *, bool);
typedef void (*Action)(void *, int32_t, uint64_t);
enum { Refresh = 1, Open, Settings, Stop, Cancel, Confirm };

static id decode(const char *text) {
    NSData *data = [NSData dataWithBytes:text length:strlen(text)];
    return [NSJSONSerialization JSONObjectWithData:data options:NSJSONReadingFragmentsAllowed error:nil];
}

// Each petal starts at the centre gap and rounds its outer corner more deeply.
static void petal(CGFloat x, CGFloat y, CGFloat dx, CGFloat dy) {
    NSPoint inner = NSMakePoint(x, y), outer = NSMakePoint(x + dx, y + dy);
    NSPoint a = NSMakePoint(outer.x, y), b = NSMakePoint(x, outer.y);
    NSBezierPath *path = [NSBezierPath bezierPath];
    [path moveToPoint:NSMakePoint(x + dx / 2, y)];
    [path appendBezierPathWithArcFromPoint:a toPoint:outer radius:1.25];
    [path appendBezierPathWithArcFromPoint:outer toPoint:b radius:fabs(dx) - 1.5];
    [path appendBezierPathWithArcFromPoint:b toPoint:inner radius:1.25];
    [path appendBezierPathWithArcFromPoint:inner toPoint:a radius:1.25];
    [path closePath];
    [path fill];
}

static NSImage *svodeIcon(NSString *name) {
    // Keep a full point between the four petals at menu-bar scale. AppKit
    // colours the template for the current background and selection.
    NSImage *image = [NSImage imageWithSize:NSMakeSize(16, 16) flipped:YES drawingHandler:^BOOL(NSRect rect) {
        CGFloat x = NSMidX(rect), y = NSMidY(rect);
        [NSColor.blackColor setFill];
        petal(x - 0.5, y - 0.5, -7, -7);
        petal(x + 0.5, y - 0.5, 5.5, -5.5);
        petal(x - 0.5, y + 0.5, -6.5, 6.5);
        petal(x + 0.5, y + 0.5, 7.5, 7.5);
        return YES;
    }];
    [image setTemplate:YES];
    image.accessibilityDescription = name;
    return image;
}

@interface SvodeMenu : NSObject <NSMenuDelegate>
@property void *context;
@property Poll poll;
@property Action send;
@property BOOL resident, tracking, closing, pending;
@property (strong) NSMenuItem *openItem, *settings;
@property (strong) NSMenu *menu;
@property (strong) NSMenuItem *stop, *retry;
@property (strong) NSStatusItem *item;
@property (strong) NSAlert *alert;
@end

@implementation SvodeMenu

- (NSMenuItem *)add:(NSString *)title command:(NSInteger)command {
    NSMenuItem *item = [self.menu addItemWithTitle:title action:@selector(choose:) keyEquivalent:@""];
    item.target = self;
    item.tag = command;
    return item;
}

- (void)start {
    NSDictionary *initial = decode(self.poll(self.context, true));
    NSDictionary *labels = initial[@"Menu"][@"labels"];
    self.menu = [[NSMenu alloc] initWithTitle:labels[@"icon"]];
    self.menu.autoenablesItems = NO;
    self.menu.delegate = self;
    self.retry = [self add:labels[@"retry"] command:Refresh];
    self.retry.hidden = YES;
    [self.menu addItem:NSMenuItem.separatorItem];
    self.openItem = [self add:labels[@"open"] command:Open];
    self.settings = [self add:labels[@"settings"] command:Settings];
    [self.menu addItem:NSMenuItem.separatorItem];
    self.stop = [self add:labels[@"stop"] command:Stop];
    self.stop.enabled = NO;
    if (self.resident) {
        self.item = [NSStatusBar.systemStatusBar statusItemWithLength:NSSquareStatusItemLength];
        NSStatusBarButton *button = self.item.button;
        NSString *name = labels[@"icon"];
        button.image = svodeIcon(name);
        button.toolTip = name;
        button.accessibilityLabel = name;
        self.item.menu = self.menu;
    }
    [NSWorkspace.sharedWorkspace.notificationCenter addObserver:self selector:@selector(wake:)
        name:NSWorkspaceDidWakeNotification object:nil];
}

- (void)wake:(NSNotification *)notification {
    self.send(self.context, Refresh, 0);
}

- (void)menuNeedsUpdate:(NSMenu *)menu {
    if (!self.tracking) [self display:decode(self.poll(self.context, true))];
}

- (void)menuWillOpen:(NSMenu *)menu {
    self.tracking = YES;
    self.send(self.context, Refresh, 0);
}

- (void)menuDidClose:(NSMenu *)menu {
    self.tracking = NO;
}

- (void)choose:(NSMenuItem *)item {
    if (self.pending || self.alert) return;
    self.pending = item.tag == Stop;
    self.send(self.context, (int32_t)item.tag, 0);
    if (item.tag == Refresh) [self performSelector:@selector(reveal) withObject:nil afterDelay:0];
}

- (void)reveal {
    if (self.tracking || self.closing || self.pending || self.alert) return;
    [NSApp activateIgnoringOtherApps:YES];
    BOOL chosen = [self.menu popUpMenuPositioningItem:nil atLocation:NSEvent.mouseLocation inView:nil];
    if (!chosen && !self.resident) [self finish];
}

- (void)display:(NSDictionary *)event {
    NSDictionary *model = event[@"Menu"];
    NSDictionary *labels = model[@"labels"];
    if (!self.tracking) {
        self.menu.title = labels[@"icon"];
        self.openItem.title = labels[@"open"];
        self.settings.title = labels[@"settings"];
        self.retry.title = labels[@"retry"];
        self.stop.title = labels[@"stop"];
    }
    NSStatusBarButton *button = self.item.button;
    NSString *name = event[@"icon"];
    if (button && ![button.toolTip isEqual:name]) {
        button.toolTip = name;
        button.accessibilityLabel = name;
        button.image.accessibilityDescription = name;
    }
    NSArray *rows = model[@"rows"];
    // Keep the command items and any keyboard selection stable while tracking.
    NSInteger count = [self.menu indexOfItem:self.retry];
    while (count > (NSInteger)rows.count) [self.menu removeItemAtIndex:--count];
    while (count < (NSInteger)rows.count) {
        NSMenuItem *item = [self.menu insertItemWithTitle:@"" action:NULL keyEquivalent:@"" atIndex:count++];
        item.enabled = NO;
    }
    for (NSInteger i = 0; i < count; ++i) {
        NSMenuItem *item = [self.menu itemAtIndex:i];
        if (![item.title isEqual:rows[i]]) item.title = rows[i];
    }
    self.retry.hidden = ![model[@"retry"] boolValue];
    self.stop.enabled = [model[@"stop"] boolValue] && !self.pending;
    if ([event[@"reveal"] boolValue])
        [self performSelector:@selector(reveal) withObject:nil afterDelay:0];
}

- (NSScrollView *)inventory:(NSString *)text {
    NSScrollView *scroll = [[NSScrollView alloc] initWithFrame:NSMakeRect(0, 0, 360, 154)];
    scroll.hasVerticalScroller = YES;
    scroll.autohidesScrollers = YES;
    scroll.borderType = NSBezelBorder;
    NSTextView *view = [[NSTextView alloc] initWithFrame:(NSRect){NSZeroPoint, scroll.contentSize}];
    view.editable = NO;
    view.selectable = YES;
    view.verticallyResizable = YES;
    view.autoresizingMask = NSViewWidthSizable;
    view.textContainer.widthTracksTextView = YES;
    view.textContainerInset = NSMakeSize(4, 4);
    view.font = [NSFont systemFontOfSize:NSFont.systemFontSize];
    view.string = text;
    scroll.documentView = view;
    [view scrollRangeToVisible:NSMakeRange(0, 0)];
    return scroll;
}

- (void)dialog:(NSDictionary *)model {
    if (self.closing) return;
    NSDictionary *prompt = model[@"prompt"];
    BOOL stop = model[@"id"] != NSNull.null;
    NSAlert *alert = [[NSAlert alloc] init];
    self.alert = alert;
    alert.messageText = prompt[@"title"];
    alert.informativeText = prompt[@"message"];
    [alert addButtonWithTitle:prompt[stop ? @"cancel" : @"ok"]].keyEquivalent = @"\r";
    if (stop) {
        alert.alertStyle = NSAlertStyleWarning;
        alert.accessoryView = [self inventory:prompt[@"work"]];
        NSButton *accept = [alert addButtonWithTitle:prompt[@"confirm"]];
        accept.keyEquivalent = @"";
        if (@available(macOS 11.0, *)) accept.hasDestructiveAction = YES;
    }
    [NSApp activateIgnoringOtherApps:YES];
    // Escape must cancel even when the inventory text view has focus or the
    // localized cancel title differs from the system language.
    id escape = [NSEvent addLocalMonitorForEventsMatchingMask:NSEventMaskKeyDown handler:^NSEvent *(NSEvent *event) {
        if (event.window == alert.window && [event.charactersIgnoringModifiers isEqual:@"\033"]) {
            [NSApp stopModalWithCode:NSAlertFirstButtonReturn];
            return nil;
        }
        return event;
    }];
    NSModalResponse response = [alert runModal];
    [NSEvent removeMonitor:escape];
    self.alert = nil;
    self.pending = NO;
    if (self.closing || response == NSModalResponseAbort) return;
    if (stop) {
        self.pending = response == NSAlertSecondButtonReturn;
        self.send(self.context, self.pending ? Confirm : Cancel, [model[@"id"] unsignedLongLongValue]);
    }
    if (!self.resident && !self.pending) [self finish];
}

- (void)finish {
    self.closing = YES;
    [NSObject cancelPreviousPerformRequestsWithTarget:self];
    [self.menu cancelTrackingWithoutAnimation];
    if (self.alert) [NSApp abortModal];
    if (self.item) [NSStatusBar.systemStatusBar removeStatusItem:self.item];
    [NSApp stop:nil];
    [NSApp postEvent:[NSEvent otherEventWithType:NSEventTypeApplicationDefined location:NSZeroPoint
        modifierFlags:0 timestamp:0 windowNumber:0 context:nil subtype:0 data1:0 data2:0] atStart:NO];
}

- (void)tick:(NSTimer *)timer {
    if (self.closing) return;
    for (;;) {
        const char *text = self.poll(self.context, false);
        if (!text) { [self finish]; return; }
        if (!*text) return;
        id event = decode(text);
        if ([event isEqual:@"Dismiss"]) {
            [NSObject cancelPreviousPerformRequestsWithTarget:self];
            if (self.alert) [NSApp abortModal];
            self.pending = NO;
            return;
        } else if (event[@"Menu"]) {
            [self display:event];
        } else {
            [self.menu cancelTrackingWithoutAnimation];
            // Run outside this timer callback so an owner change or EOF can
            // still close the alert while the modal event loop is active.
            [self performSelector:@selector(dialog:) withObject:event afterDelay:0];
            return;
        }
    }
}
@end

void svode_menu_run(void *ctx, bool resident, Poll poll, Action send) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];
        SvodeMenu *host = [SvodeMenu new];
        host.context = ctx;
        host.resident = resident;
        host.poll = poll;
        host.send = send;
        [host start];
        NSTimer *timer = [NSTimer timerWithTimeInterval:0.06 target:host selector:@selector(tick:)
            userInfo:nil repeats:YES];
        for (NSRunLoopMode mode in @[NSDefaultRunLoopMode, NSModalPanelRunLoopMode, NSEventTrackingRunLoopMode])
            [NSRunLoop.mainRunLoop addTimer:timer forMode:mode];
        [NSApp run];
        [timer invalidate];
        [NSWorkspace.sharedWorkspace.notificationCenter removeObserver:host];
        [NSObject cancelPreviousPerformRequestsWithTarget:host];
    }
}
