SECTIONS {
    . = 0x80010000;
    .text : { *(.entry) *(.text*) }
    code_end = .;
    .data : { *(.rodata*) *(.data*) }
    .bss : { *(.bss*) *(COMMON) }
    /DISCARD/ : { *(.MIPS*) *(.reginfo) *(.pdr) *(.comment) *(.note*) *(.gnu*) *(.mdebug*) }
}
