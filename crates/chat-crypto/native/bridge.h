#ifndef IRKKI_OTR_BRIDGE_H
#define IRKKI_OTR_BRIDGE_H
typedef struct irkki_otr irkki_otr;
typedef struct irkki_otr_packet {
    int kind;
    char *peer, *text;
    struct irkki_otr_packet *next;
}
irkki_otr_packet;
irkki_otr *irkki_otr_new(const char *dir,const char *nick);
void irkki_otr_free(irkki_otr *o);
int irkki_otr_run(irkki_otr *o,const char *op,const char *peer,const char *text,int budget);
irkki_otr_packet *irkki_otr_packets(irkki_otr *o);
void irkki_otr_clear(irkki_otr *o);
#endif
