; The app's receiver for program downloads. The phone's firmware puts a program file's
; first 4 KB at 38000 (logical B000 here) and, at the end of a block once the second part
; has begun, jumps to B100. The app's first block is just this code and one byte of the
; second part, so it runs before anything is written to the program memory. From then on
; the app sends the 32 KB program in small packets, each with a CRC; one that arrives
; damaged is answered 15 15 and sent again, so a bad line costs a packet, not the call.
;
; Packets are told apart by a pause on the line (GAP). Each ends with a CRC-16 (CCITT,
; FFFF start, high byte first) of everything before it.
;   'W' off.lo off.hi data...   write the data (zero runs packed as 00 n) at 20000+off
;   'C' off.lo off.hi n.lo n.hi  the CRC-16 of n bytes of the program memory at 20000+off
;   'E'                          done: restart, and the firmware checks and runs the program
; Answers: 06 crc.hi crc.lo (the packet's own CRC), then for 'C' the memory's CRC (hi, lo);
; 15 15 for a damaged packet. With no whole packet for about 20 s it restarts by itself.

GAP     EQU 6000        ; polls without a byte that end a packet (about 50 ms)
IDLEMAX EQU 400         ; gaps without a whole packet before it gives up (about 20 s)
BUF     EQU 0B800h
LATCH   EQU 0BF00h
IDLE    EQU 0BF02h
LEN     EQU 0BF04h
PCRC    EQU 0BF06h
STACK   EQU 0BFF0h

        ORG 0B100h
        JR ENTRY
SUMW:   DW 0            ; the sum of the bytes from ENTRY to the end, put in by the app
ENTRY:  PUSH BC
        PUSH DE
        LD HL,ENTRY
        LD BC,THE_END-ENTRY
        LD DE,0
SUM1:   LD A,(HL)
        ADD A,E
        LD E,A
        JR NC,SUM2
        INC D
SUM2:   INC HL
        DEC BC
        LD A,B
        OR C
        JR NZ,SUM1
        LD HL,(SUMW)
        OR A
        SBC HL,DE
        POP DE
        POP BC
        JR Z,START
        ; this code arrived damaged: hand the block back to the firmware's receiver (A94D,
        ; through its bank 25 restore at 35CE), whose own check of the block then fails
        LD A,08h
        OUT0 (04h),A
        LD HL,0A94Dh
        PUSH HL
        JP 35CEh

START:  DI
        LD SP,STACK
        XOR A
        OUT0 (04h),A        ; ASCI0: no interrupts, this code polls it
        LD A,(0E019h)       ; the firmware's copy of the board latch
        OR 10h              ; bit 4: the program memory (20000-27FFF) takes writes
        LD (LATCH),A
        CALL LATCHW
        CALL QUIET          ; let the rest of the block's frame go by
        LD A,06h
        CALL SENDB
        LD A,'R'
        CALL SENDB
        LD A,'X'
        CALL SENDB
        LD HL,IDLEMAX
        LD (IDLE),HL

MAIN:   CALL PACKET         ; DE = its length
        LD A,D
        OR A
        JR NZ,MAIN1
        LD A,E
        CP 3
        JP C,MAIN           ; one or two stray bytes: line noise, no answer
MAIN1:  DEC DE
        DEC DE
        LD (LEN),DE
        LD HL,BUF
        CALL CRC            ; BC = the CRC of all but the last two bytes
        LD HL,BUF
        LD DE,(LEN)
        ADD HL,DE
        LD A,(HL)
        CP B
        JP NZ,BAD
        INC HL
        LD A,(HL)
        CP C
        JP NZ,BAD
        LD (PCRC),BC
        LD HL,IDLEMAX
        LD (IDLE),HL
        LD A,(BUF)
        CP 'W'
        JR Z,WRITE
        CP 'C'
        JP Z,CHECK
        CP 'E'
        JP Z,FINISH
BAD:    LD A,15h
        CALL SENDB
        LD A,15h
        CALL SENDB
        JP MAIN

WRITE:  LD HL,(BUF+1)
        CALL MAP
        JP NC,BAD
        EX DE,HL            ; DE = where it goes
        LD HL,(LEN)
        LD BC,0-3
        ADD HL,BC
        LD B,H
        LD C,L              ; BC = data bytes
        LD HL,BUF+3
WR1:    LD A,B
        OR C
        JR Z,WRDONE
        LD A,(HL)
        INC HL
        DEC BC
        OR A
        JR NZ,WR3
        LD A,B              ; 00 n: n zeros
        OR C
        JP Z,BAD
        LD A,(HL)
        INC HL
        DEC BC
        OR A
        JR Z,WR1
        PUSH BC
        LD B,A
WR2:    XOR A
        CALL PUT
        JR NC,WRBAD
        DJNZ WR2
        POP BC
        JR WR1
WR3:    CALL PUT
        JP NC,BAD
        JR WR1
WRBAD:  POP BC
        JP BAD
WRDONE: CALL ACK
        JP MAIN

CHECK:  LD HL,(BUF+1)
        CALL MAP
        JP NC,BAD
        LD DE,(BUF+3)
        CALL CRC
        PUSH BC
        CALL ACK
        POP BC
        LD A,B
        CALL SENDB
        LD A,C
        CALL SENDB
        JP MAIN

FINISH: CALL ACK
ABORT:  LD BC,0             ; let the last bytes go out
FIN1:   IN A,(0A0h)
        DEC BC
        LD A,B
        OR C
        JR NZ,FIN1
        LD A,02h
        LD (LATCH),A
        CALL LATCHW         ; the latch as the firmware starts it
        XOR A
        OUT0 (30h),A        ; DMA off
        OUT0 (04h),A        ; serial interrupts off
        OUT0 (05h),A
        OUT0 (10h),A        ; timers off
        JP 0000h            ; start again: the firmware checks the program and runs it

; write the latch: port A4 bit 0 makes address 0005 the latch
LATCHW: LD A,01h
        OUT (0A4h),A
        LD A,(LATCH)
        LD (0005h),A
        XOR A
        OUT (0A4h),A
        RET

; HL = an offset in the program memory -> CBR maps its 8 KB at E000, HL = its address there.
; No carry when the offset is past 7FFF.
MAP:    LD A,H
        CP 80h
        RET NC
        RLCA
        RLCA
        RLCA
        AND 03h
        ADD A,A
        ADD A,12h
        OUT0 (38h),A
        LD A,H
        AND 1Fh
        OR 0E0h
        LD H,A
        SCF
        RET

; write A at DE and step on; no carry when DE ran past the 8 KB window
PUT:    PUSH AF
        IN A,(0A0h)         ; watchdog: long zero runs take a while
        LD A,D
        OR A
        JR Z,PUTX
        POP AF
        LD (DE),A
        INC DE
        SCF
        RET
PUTX:   POP AF
        OR A
        RET

; 06 and the packet's CRC
ACK:    LD A,06h
        CALL SENDB
        LD BC,(PCRC)
        LD A,B
        CALL SENDB
        LD A,C
        CALL SENDB
        RET

; one packet into BUF, its length in DE; gives up (ABORT) when nothing whole comes for long
PACKET: CALL GETB
        JR C,PKT1
        LD HL,(IDLE)
        DEC HL
        LD (IDLE),HL
        LD A,H
        OR L
        JP Z,ABORT
        JR PACKET
PKT1:   LD HL,BUF
        LD DE,0
PKT2:   LD B,A
        LD A,D
        CP 2                ; at most 512 bytes; more is noise
        JR NC,PKT3
        LD (HL),B
        INC HL
        INC DE
        JR PKT4
PKT3:   PUSH HL
        LD HL,(IDLE)
        DEC HL
        LD (IDLE),HL
        LD A,H
        OR L
        POP HL
        JP Z,ABORT
PKT4:   CALL GETB
        JR C,PKT2
        RET

; wait for a pause on the line (at most 256 bytes)
QUIET:  LD B,0
QUIET1: CALL GETB
        RET NC
        DJNZ QUIET1
        RET

; a byte from ASCI0 into A with carry, or no carry after GAP polls without one
GETB:   PUSH BC
        LD BC,GAP
GETB1:  IN A,(0A0h)         ; the strobe the firmware makes at every tick (the watchdog)
        IN0 A,(04h)
        RLCA                ; RDRF
        JR C,GETB2
        DEC BC
        LD A,B
        OR C
        JR NZ,GETB1
        POP BC
        RET
GETB2:  RRCA
        AND 70h             ; overrun, parity or framing error
        JR Z,GETB3
        IN0 A,(00h)
        AND 0F7h            ; reset the error flags
        OUT0 (00h),A
GETB3:  IN0 A,(08h)
        POP BC
        SCF
        RET

; send A on ASCI0 (gives up after about a second)
SENDB:  PUSH BC
        PUSH AF
        LD BC,0
SENDB1: IN A,(0A0h)
        IN0 A,(04h)
        AND 02h
        JR NZ,SENDB2
        DEC BC
        LD A,B
        OR C
        JR NZ,SENDB1
SENDB2: POP AF
        OUT0 (06h),A
        POP BC
        RET

; BC = CRC-16 (CCITT, FFFF start) of DE bytes at HL
CRC:    LD BC,0FFFFh
CRC1:   LD A,D
        OR E
        RET Z
        IN A,(0A0h)
        LD A,(HL)
        XOR B
        LD B,A
        PUSH DE
        LD D,8
CRC2:   SLA C
        RL B
        JR NC,CRC3
        LD A,B
        XOR 10h
        LD B,A
        LD A,C
        XOR 21h
        LD C,A
CRC3:   DEC D
        JR NZ,CRC2
        POP DE
        INC HL
        DEC DE
        JR CRC1
THE_END:
