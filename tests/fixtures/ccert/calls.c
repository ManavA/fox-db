int plain(int);
int shared(int);
int alias(int);
int direct(void) { return plain(1); }
int external(void) { return shared(2); }
int indirect(int (*alias)(int)) { return alias(3); }
#define plain(value) ((value) + 1)
int macro_call(void) { return plain(4); }
