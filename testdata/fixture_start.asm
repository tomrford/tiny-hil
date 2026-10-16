; Entry point of the fixture, standing in for the C startup code: set up the
; stack and CPU modes, initialise data, then call main. Like real firmware, a
; debugger that runs to main after loading halts after initialisation.

        .global _c_int00, main, fixture_init

__stack: .usect ".stack", 0

        .text
_c_int00:
        MOV     SP, #__stack
        SPM     0
        C28OBJ
        C28ADDR
        C28MAP
        CLRC    PAGE0
        MOVW    DP, #0
        CLRC    OVM
        ASP
        LCR     fixture_init
        LCR     main
done:   B       done, UNC
