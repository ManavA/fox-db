namespace first {
int select(int value) { return value; }
int select(double value) { return static_cast<int>(value); }
}
namespace second {
int select(int value) { return value + 1; }
}
int integer(void) { return first::select(6); }
int decimal(void) { return first::select(7.5); }
int qualified(void) { return second::select(8); }
