
// This adapter is MIT licensed, like Irkki. libotr is dynamically linked.
#ifdef IRKKI_WITH_OTRV4
#define irkki_otr irkki_otr_v3
#define irkki_otr_new irkki_otr_v3_new
#define irkki_otr_free irkki_otr_v3_free
#define irkki_otr_run irkki_otr_v3_run
#define irkki_otr_packets irkki_otr_v3_packets
#define irkki_otr_clear irkki_otr_v3_clear
#endif
#include "bridge.h"
#include <stdlib.h>
#include <string.h>
#include <stdio.h>
#include <unistd.h>
#include <fcntl.h>
#include <sys/stat.h>
#ifdef _WIN32
#include <io.h>
#include <windows.h>
#include <errno.h>
#define fsync _commit
static wchar_t *wide_path(const char *path) {
    int n=MultiByteToWideChar(CP_UTF8,MB_ERR_INVALID_CHARS,path,-1,NULL,0);
    if(!n) {errno=EINVAL;return NULL;}
    wchar_t *out=malloc((size_t)n*sizeof(*out));
    if(!out) {errno=ENOMEM;return NULL;}
    if(!MultiByteToWideChar(CP_UTF8,MB_ERR_INVALID_CHARS,path,-1,out,n)) {free(out);errno=EINVAL;return NULL;}
    return out;
}
static int native_open(const char *path,int flags,int mode) {
    wchar_t *p=wide_path(path);if(!p)return -1;
    int fd=_wopen(p,flags|_O_BINARY,mode);free(p);return fd;
}
static int native_access(const char *path,int mode) {
    wchar_t *p=wide_path(path);if(!p)return -1;
    int result=_waccess(p,mode);free(p);return result;
}
static int native_unlink(const char *path) {
    wchar_t *p=wide_path(path);if(!p)return -1;
    int result=_wunlink(p);free(p);return result;
}
static FILE *native_read(const char *path) {
    wchar_t *p=wide_path(path);if(!p)return NULL;
    FILE *f=_wfopen(p,L"rb");free(p);return f;
}
static int native_replace(const char *from,const char *to) {
    wchar_t *a=wide_path(from),*b=wide_path(to);
    int result=a && b && MoveFileExW(a,b,MOVEFILE_REPLACE_EXISTING|MOVEFILE_WRITE_THROUGH)?0:-1;
    free(a);free(b);return result;
}
#else
#define native_open open
#define native_access access
#define native_unlink unlink
#define native_replace rename
static FILE *native_read(const char *path) {return fopen(path,"rb");}
#endif
#include <libotr/proto.h>
#include <libotr/message.h>
#include <libotr/privkey.h>
struct smp_state {
    int asked;
    unsigned char fingerprint[20];
};
static const OtrlMessageAppOps ops;
static struct smp_state *smp_state(ConnContext *ctx) {
    if(!ctx)return NULL;
    if(!ctx->app_data) {
        ctx->app_data=calloc(1,sizeof(struct smp_state));
        ctx->app_data_free=free;
    }
    return ctx->app_data;
}
struct start {
    char *peer;
    struct start *next;
};
struct irkki_otr {
    char *nick;
    struct start *starts;
    OtrlUserState us;
    char *dir;
    int budget, failed, count, trust_save_failed;
    irkki_otr_packet *head, **tail;
};
static const char *account = "irkki", *protocol = "irc";
static void add(irkki_otr *o,int kind,const char *peer,const char *text) {
    if (++o->count>512) {
        o->failed=1;
        return;
    }
    irkki_otr_packet *p=calloc(1,sizeof(*p));
    if (!p) {
        o->failed=1;
        return;
    }
    p->kind=kind;
    p->peer=strdup(peer?peer:"");
    p->text=strdup(text?text:"");
    if (!p->peer || !p->text) {
        free(p->peer);
        free(p->text);
        free(p);
        o->failed=1;
        return;
    }
    *o->tail=p;
    o->tail=&p->next;
}
static void fail(irkki_otr *o,const char *text) {
    o->failed=1;
    add(o,3,"",text);
}
void irkki_otr_clear(irkki_otr *o) {
    irkki_otr_packet *p=o->head;
    while (p) {
        irkki_otr_packet *n=p->next;
        free(p->peer);
        free(p->text);
        free(p);
        p=n;
    }
    o->head=NULL;
    o->tail=&o->head;
    o->count=0;
    o->failed=0;
}
irkki_otr_packet *irkki_otr_packets(irkki_otr *o) {
    return o->head;
}
static char *path(irkki_otr *o,const char *name) {
    size_t n=strlen(o->dir)+strlen(name)+2;
    char *p=malloc(n);
    if(p)snprintf(p,n,"%s/%s",o->dir,name);
    return p;
}
// All writes use private exclusive temporary files and an atomic rename.
static int save(irkki_otr *o,const char *name,int kind) {
    char tmpname[64];
    snprintf(tmpname,sizeof(tmpname),"%s.tmp",name);
    char *tmp=path(o,tmpname),*dest=path(o,name);
    if(!tmp || !dest) {
        free(tmp);
        free(dest);
        return -1;
    }
    int fd=native_open(tmp,O_CREAT|O_EXCL|O_RDWR,0600);
    if(fd<0) {
        free(tmp);
        free(dest);
        return -1;
    }
    FILE *f=fdopen(fd,"w+b");
    if(!f) {
        close(fd);
        native_unlink(tmp);
        free(tmp);
        free(dest);
        return -1;
    }
    gcry_error_t err;
    if(kind==0)err=otrl_privkey_generate_FILEp(o->us,f,account,protocol);
    else if(kind==1)err=otrl_privkey_write_fingerprints_FILEp(o->us,f);
    else err=otrl_instag_generate_FILEp(o->us,f,account,protocol);
    int bad=err!=0;
    if(fflush(f)!=0 || fsync(fd)!=0)bad=1;
    if(fclose(f)!=0)bad=1;
    if(!bad && native_replace(tmp,dest)!=0)bad=1;
    if(bad)native_unlink(tmp);
    free(tmp);
    free(dest);
    return bad?-1:0;
}
static OtrlPolicy policy(void *data,ConnContext *ctx) {
    (void)data;
    (void)ctx;
    return OTRL_POLICY_ALLOW_V3|OTRL_POLICY_REQUIRE_ENCRYPTION;
}
static int online(void *data,const char *a,const char *p,const char *r) {
    (void)data;
    (void)a;
    (void)p;
    (void)r;
    return 1;
}
static int maxsize(void *data,ConnContext *ctx) {
    (void)ctx;
    return ((irkki_otr*)data)->budget;
}
static void inject(void *data,const char *a,const char *p,const char *r,const char *m) {
    irkki_otr *o=data;
    if(strlen(m)<=(size_t)o->budget) {
        add(o,1,r,m);
        return;
    }
    // libotr disconnects bypass its usual fragmentation path. Fragment those
    // frames through libotr as well, using their actual recipient instance.
    otrl_instag_t sender=0,receiver=0;
    if(otrl_proto_instance(m,&sender,&receiver)) {
        fail(o,"Invalid OTR message");
        return;
    }
    ConnContext *ctx=otrl_context_find(o->us,r,a,p,receiver,0,NULL,NULL,NULL);
    if(!ctx || ctx->protocol_version!=3) {
        fail(o,"Cannot fragment OTR message");
        return;
    }
    int count=((int)strlen(m)-1)/(o->budget-37)+1;
    char **fragments=NULL;
    if(otrl_proto_fragment_create(o->budget,count,&fragments,ctx,m)) {
        fail(o,"OTR fragmentation failed");
        return;
    }
    for(int i=0;i<count;i++)add(o,1,r,fragments[i]);
    otrl_proto_fragment_free(&fragments,count);
}
static void fingerprints(void *data) {
    irkki_otr *o=data;
    o->trust_save_failed=save(o,"fingerprints",1)!=0;
    if(o->trust_save_failed)fail(o,"Cannot save OTR fingerprints; sending is blocked");
}
static void instag(void *data,const char *a,const char *p) {
    (void)a;
    (void)p;
    if(save(data,"instags",2))fail(data,"Cannot save OTR instance tag");
}
static void status(irkki_otr *o,ConnContext *ctx) {
    char own[45],remote[45],line[320];
    if(otrl_privkey_fingerprint(o->us,own,account,protocol)) {
        snprintf(line,sizeof(line),"Your OTR fingerprint: %s",own);
        add(o,3,"",line);
    }
    if(ctx && ctx->msgstate==OTRL_MSGSTATE_ENCRYPTED && ctx->protocol_version==3 && ctx->active_fingerprint) {
        otrl_privkey_hash_to_human(remote,ctx->active_fingerprint->fingerprint);
        snprintf(line,sizeof(line),"OTRv3 with %s: %s; peer fingerprint: %s",ctx->username,otrl_context_is_fingerprint_trusted(ctx->active_fingerprint)?"verified":"UNVERIFIED (sending blocked; verify out of band)",remote);
    }
    else snprintf(line,sizeof(line),"OTR session is not encrypted; plaintext sends are blocked");
    add(o,3,"",line);
}
static void secure(void *data,ConnContext *ctx) {
    struct smp_state *s=smp_state(ctx);
    if(s)s->asked=0;
    status(data,ctx);
}
static void insecure(void *data,ConnContext *ctx) {
    struct smp_state *s=smp_state(ctx);
    if(s)s->asked=0;
    add(data,3,"","OTR session ended; plaintext sends remain blocked");
}
static void stillsecure(void *data,ConnContext *ctx,int reply) {
    (void)reply;
    status(data,ctx);
}
static void event(void *data,OtrlMessageEvent ev,ConnContext *ctx,const char *m,gcry_error_t err) {
    (void)ctx;
    (void)m;
    (void)err;
    switch(ev) {
        case OTRL_MSGEVENT_ENCRYPTION_ERROR:case OTRL_MSGEVENT_SETUP_ERROR: case OTRL_MSGEVENT_RCVDMSG_UNREADABLE:case OTRL_MSGEVENT_RCVDMSG_MALFORMED: add(data,3,"","OTR protocol error; message was not delivered");
        break;
        case OTRL_MSGEVENT_CONNECTION_ENDED:insecure(data,ctx);
        break;
        default:break;
    }
}
static void smp(void *data,OtrlSMPEvent ev,ConnContext *ctx,unsigned short progress,char *question) {
    irkki_otr *o=data;
    struct smp_state *s=smp_state(ctx);
    if(!s) {fail(o,"Cannot track SMP authentication");return;}
    s->asked=0;
    char line[768];
    switch(ev) {
        case OTRL_SMPEVENT_ASK_FOR_SECRET:
        case OTRL_SMPEVENT_ASK_FOR_ANSWER:
            if(!ctx->active_fingerprint) {fail(o,"SMP request has no active fingerprint");return;}
            s->asked=1;
            memcpy(s->fingerprint,ctx->active_fingerprint->fingerprint,20);
            if(ev==OTRL_SMPEVENT_ASK_FOR_ANSWER) {
                char safe[501];size_t i=0;
                if(question)for(;i<500 && question[i];i++)safe[i]=(unsigned char)question[i]<32 || (unsigned char)question[i]==127?'?':question[i];
                safe[i]=0;
                snprintf(line,sizeof(line),"SMP question: %s. Respond with /otr smp respond <secret> or /otr smp abort",safe);
                add(o,3,"",line);
            } else add(o,3,"","Peer requested SMP authentication; use /otr smp respond <shared secret> or /otr smp abort");
            break;
        case OTRL_SMPEVENT_IN_PROGRESS:
            snprintf(line,sizeof(line),"SMP authentication in progress (%u%%)",(unsigned int)progress);
            add(o,3,"",line);break;
        case OTRL_SMPEVENT_SUCCESS:
            /* libotr decides which fingerprint is authenticated. In particular,
             * answering a question does not authenticate its sender. */
            add(o,3,"","SMP authentication succeeded; check /otr status for peer verification. If you answered a question, ask your own to authenticate the peer.");
            status(o,ctx);break;
        case OTRL_SMPEVENT_FAILURE:
            add(o,3,"","SMP authentication failed: the secrets did not match");break;
        case OTRL_SMPEVENT_ABORT:
            add(o,3,"","SMP authentication aborted");break;
        case OTRL_SMPEVENT_CHEATED:
        case OTRL_SMPEVENT_ERROR:
            otrl_message_abort_smp(o->us,&ops,o,ctx);
            add(o,3,"","SMP authentication error; exchange aborted");break;
        default:break;
    }
}
static const OtrlMessageAppOps ops= {
    .policy=policy,.is_logged_in=online,.inject_message=inject, .write_fingerprints=fingerprints,.gone_secure=secure,.gone_insecure=insecure, .still_secure=stillsecure,.max_message_size=maxsize,.handle_msg_event=event, .create_instag=instag,.handle_smp_event=smp
};
irkki_otr *irkki_otr_new(const char *dir,const char *nick) {
    static int initialized=0;
    if(!initialized) {
        if(otrl_init(OTRL_VERSION_MAJOR,OTRL_VERSION_MINOR,OTRL_VERSION_SUB)!=0)return NULL;
        initialized=1;
    }
    irkki_otr *o=calloc(1,sizeof(*o));
    if(!o)return NULL;
    o->nick=strdup(nick);
    o->dir=strdup(dir);
    o->us=otrl_userstate_create();
    o->tail=&o->head;
    o->budget=80;
    if(!o->nick || !o->dir || !o->us) {
        irkki_otr_free(o);
        return NULL;
    }
    char *key=path(o,"keys"),*fp=path(o,"fingerprints"),*it=path(o,"instags");
    if(!key || !fp || !it) {
        free(key);
        free(fp);
        free(it);
        irkki_otr_free(o);
        return NULL;
    }
    int bad=0;
    if(native_access(key,F_OK)==0) {
        FILE *f=native_read(key);bad=!f || otrl_privkey_read_FILEp(o->us,f)!=0;if(f)fclose(f);
    }
    else bad=save(o,"keys",0)!=0;
    if(!bad && !otrl_privkey_find(o->us,account,protocol))bad=1;
    if(!bad && native_access(fp,F_OK)==0) {
        FILE *f=native_read(fp);bad=!f || otrl_privkey_read_fingerprints_FILEp(o->us,f,NULL,NULL)!=0;if(f)fclose(f);
    }
    if(!bad && native_access(it,F_OK)==0) {
        FILE *f=native_read(it);bad=!f || otrl_instag_read_FILEp(o->us,f)!=0;if(f)fclose(f);
    }
    free(key);
    free(fp);
    free(it);
    if(bad) {
        irkki_otr_free(o);
        return NULL;
    }
    return o;
}
void irkki_otr_free(irkki_otr *o) {
    if(!o)return;
    irkki_otr_clear(o);
    if(o->us)otrl_userstate_free(o->us);
    free(o->dir);
    free(o->nick);
    while(o->starts) {
        struct start *n=o->starts->next;
        free(o->starts->peer);
        free(o->starts);
        o->starts=n;
    }
    free(o);
}
static ConnContext *recent(irkki_otr *o,const char *peer) {
    return otrl_context_find(o->us,peer,account,protocol,OTRL_INSTAG_RECENT_RECEIVED,0,NULL,NULL,NULL);
}
int irkki_otr_run(irkki_otr *o,const char *op,const char *peer,const char *text,int budget) {
    irkki_otr_clear(o);
    o->budget=budget;
    if(budget<64 || budget>450) {
        fail(o,"IRC message budget is too small for OTR");
        return 1;
    }
    ConnContext *ctx=recent(o,peer);
    if(!strcmp(op,"nick")) {
        char *n=strdup(text);
        if(!n)fail(o,"Cannot set OTR nickname");
        else {
            free(o->nick);
            o->nick=n;
        }
    }
    else if(!strcmp(op,"start")) {
        struct start *s=o->starts;
        while(s && strcmp(s->peer,peer))s=s->next;
        if(!s) {
            s=calloc(1,sizeof(*s));
            if(s) {
                s->peer=strdup(peer);
                s->next=o->starts;
                o->starts=s;
            }
        }
        if(!s || !s->peer)fail(o,"Cannot start OTR");
        else {
            add(o,1,peer,"?OTRv3?");
            add(o,3,"","OTRv3 negotiation started; plaintext sends are blocked");
        }
    }
    else if(!strcmp(op,"stop"))otrl_message_disconnect_all_instances(o->us,&ops,o,account,protocol,peer);
    else if(!strcmp(op,"status"))status(o,ctx);
    else if(!strcmp(op,"distrust")) {
        int found=0;
        for(ConnContext *c=o->us->context_root;c;c=c->next) {
            if(strcmp(c->username,peer))continue;
            struct smp_state *s=smp_state(c);
            if(c->msgstate==OTRL_MSGSTATE_ENCRYPTED && c->smstate &&
                ((s && s->asked) || c->smstate->nextExpected!=OTRL_SMP_EXPECT1)) {
                if(s)s->asked=0;
                otrl_message_abort_smp(o->us,&ops,o,c);
            }
            if(c->active_fingerprint) {
                otrl_context_set_trust(c->active_fingerprint,"");found=1;
            }
        }
        if(!found)fail(o,"No peer fingerprint to distrust");
        else if(save(o,"fingerprints",1)) {o->trust_save_failed=1;fail(o,"Could not persist distrust; sending remains blocked in this connection");}
        else {o->trust_save_failed=0;add(o,3,"","Peer fingerprint is now unverified; encrypted chat sends are blocked until verification");}
    }
    else if(!strcmp(op,"smp-ask") || !strcmp(op,"smp-respond") || !strcmp(op,"smp-abort")) {
        if(!ctx || ctx->msgstate!=OTRL_MSGSTATE_ENCRYPTED || ctx->protocol_version!=3 || !ctx->active_fingerprint || !ctx->smstate) {
            fail(o,"SMP requires an active encrypted OTRv3 session");return 1;
        }
        struct smp_state *s=smp_state(ctx);
        if(!s) {fail(o,"Cannot track SMP authentication");return 1;}
        if(!strcmp(op,"smp-abort")) {
            s->asked=0;
            otrl_message_abort_smp(o->us,&ops,o,ctx);
            add(o,3,"","SMP authentication aborted");
        } else if(!strcmp(op,"smp-respond")) {
            /* libotr's respond API assumes a valid pending request and can
             * crash without one. Check both the callback and native state. */
            if(!*text || !s->asked || ctx->smstate->nextExpected!=OTRL_SMP_EXPECT1 ||
                ctx->smstate->sm_prog_state!=OTRL_SMP_PROG_OK || !ctx->smstate->g1 || !ctx->smstate->x2 || !ctx->smstate->x3 ||
                memcmp(s->fingerprint,ctx->active_fingerprint->fingerprint,20)) {
                fail(o,"No current SMP request to respond to");return 1;
            }
            s->asked=0;
            otrl_message_respond_smp(o->us,&ops,o,ctx,(const unsigned char*)text,strlen(text));
        } else {
            /* Rust provides a question/secret pair separated by a newline;
             * user-supplied newlines are rejected before this internal call. */
            const char *separator=strchr(text,'\n');
            if(!separator || !separator[1]) {fail(o,"SMP requires a nonempty secret");return 1;}
            if(s->asked || ctx->smstate->nextExpected!=OTRL_SMP_EXPECT1) {
                fail(o,"SMP is already pending; respond or abort first");return 1;
            }
            s->asked=0;
            if(separator==text)otrl_message_initiate_smp(o->us,&ops,o,ctx,(const unsigned char*)separator+1,strlen(separator+1));
            else {
                size_t question_len=(size_t)(separator-text);
                char *question=malloc(question_len+1);
                if(!question) {fail(o,"Cannot allocate SMP question");return 1;}
                memcpy(question,text,question_len);question[question_len]=0;
                otrl_message_initiate_smp_q(o->us,&ops,o,ctx,question,(const unsigned char*)separator+1,strlen(separator+1));
                free(question);
            }
            add(o,3,"","SMP authentication started; waiting for the peer");
        }
    }
    else if(!strcmp(op,"verify")) {
        if(!ctx || ctx->msgstate!=OTRL_MSGSTATE_ENCRYPTED || ctx->protocol_version!=3 || !ctx->active_fingerprint)fail(o,"No encrypted OTRv3 session to verify");
        else {
            char human[45],compact[41];
            otrl_privkey_hash_to_human(human,ctx->active_fingerprint->fingerprint);
            int n=0;
            for(int i=0;human[i];i++)if(human[i]!=' ')compact[n++]=human[i];
            compact[n]=0;
            if(strcmp(compact,text))fail(o,"Fingerprint does not match the active peer key; trust was not changed");
            else {
                char *old=strdup(ctx->active_fingerprint->trust?ctx->active_fingerprint->trust:"");
                if(!old)fail(o,"Cannot update fingerprint trust");
                else {
                    otrl_context_set_trust(ctx->active_fingerprint,"verified");
                    if(save(o,"fingerprints",1)) {
                        otrl_context_set_trust(ctx->active_fingerprint,old);
                        fail(o,"Cannot save fingerprint trust");
                    }
                    else {o->trust_save_failed=0;status(o,ctx);}
                    free(old);
                }
            }
        }
    }
    else if(!strcmp(op,"send")) {
        if(o->trust_save_failed)fail(o,"OTR trust could not be saved; message was not sent");
        else if(!ctx || ctx->msgstate!=OTRL_MSGSTATE_ENCRYPTED || ctx->protocol_version!=3)fail(o,"OTR negotiation is incomplete; message was not sent");
        else if(!ctx->active_fingerprint || !otrl_context_is_fingerprint_trusted(ctx->active_fingerprint))fail(o,"OTR fingerprint is unverified; compare it out of band and use /otr verify before sending");
        else {
            char *msg=NULL;
            gcry_error_t err=otrl_message_sending(o->us,&ops,o,account,protocol,peer,ctx->their_instance,text,NULL,&msg,OTRL_FRAGMENT_SEND_ALL,NULL,NULL,NULL);
            if(err)fail(o,"OTR encryption failed; message was not sent");
            otrl_message_free(msg);
        }
    }
    else if(!strcmp(op,"receive")) {
        if(strlen(text)>510) {
            fail(o,"Oversized OTR frame discarded");
            return 1;
        }
        // V4 uses an additional fragment identifier. A v3-only peer must
        // ignore those frames rather than treating them as v3 fragments.
        if(!strncmp(text,"?OTR|",5)) {
            int pipes=0;
            for(const char *p=text;*p && *p!=',';p++)if(*p=='|')pipes++;
            if(pipes==3)return 0;
        }
        unsigned int fi=0,fn=0,si=0,ri=0;
        if(!strncmp(text,"?OTR|",5) && (sscanf(text,"?OTR|%x|%x,%u,%u,",&si,&ri,&fi,&fn)!=4 || !fi || fi>fn || fn>512)) {
            fail(o,"Invalid or oversized OTR fragmentation");
            return 1;
        }
        int contexts=0;
        for(ConnContext *c=o->us->context_root;c;c=c->next)contexts++;
        if(contexts>=128) {
            fail(o,"OTR session instance limit reached");
            return 1;
        }
        // Simultaneous query messages otherwise initiate two crossed libotr AKEs.
        // Only one peer answers that first crossed query; all cryptographic messages
        // are still handled exclusively by libotr.
        if(otrl_proto_message_type(text)==OTRL_MSGTYPE_QUERY) {
            struct start **link=&o->starts;
            while(*link && strcmp((*link)->peer,peer))link=&(*link)->next;
            if(*link) {
                struct start *s=*link;
                *link=s->next;
                free(s->peer);
                free(s);
                if(*o->nick && strcmp(o->nick,peer)<0)return 0;
            }
        }
        if(otrl_proto_message_type(text)!=OTRL_MSGTYPE_QUERY) {
            struct start **link=&o->starts;
            while(*link && strcmp((*link)->peer,peer))link=&(*link)->next;
            if(*link) {
                struct start *s=*link;
                *link=s->next;
                free(s->peer);
                free(s);
            }
        }
        char *msg=NULL;
        OtrlTLV *tlvs=NULL;
        ConnContext *received=NULL;
        int ignore=otrl_message_receiving(o->us,&ops,o,account,protocol,peer,text,&msg,&tlvs,&received,NULL,NULL);
        if(!ignore && msg && received && received->protocol_version==3 && received->msgstate==OTRL_MSGSTATE_ENCRYPTED) {
            add(o,2,peer,msg);
            if(!received->active_fingerprint || !otrl_context_is_fingerprint_trusted(received->active_fingerprint))add(o,3,"","Received encrypted message from an UNVERIFIED OTR fingerprint");
        }
        otrl_message_free(msg);
        otrl_tlv_free(tlvs);
    }
    else if(!strcmp(op,"poll"))otrl_message_poll(o->us,&ops,o);
    else fail(o,"Unknown OTR operation");
    return o->failed;
}
