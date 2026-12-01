static int shared(int value) { return value + 1; }
int internal(void) { return shared(5); }
