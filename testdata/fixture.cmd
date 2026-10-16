--entry_point=_c_int00
-stack 0x100
MEMORY
{
PAGE 0:
    CODE   : origin = 0x008000, length = 0x000800
PAGE 1:
    DATA   : origin = 0x009000, length = 0x000800
    SHARED : origin = 0x009800, length = 0x000080
}
SECTIONS
{
    .text   : > CODE,   PAGE = 0
    .cinit  : > CODE,   PAGE = 0
    .bss    : > DATA,   PAGE = 1
    .data   : > DATA,   PAGE = 1
    .const  : > DATA,   PAGE = 1
    .stack  : > DATA,   PAGE = 1
    shared  : > SHARED, PAGE = 1
}
